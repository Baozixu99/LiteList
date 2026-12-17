//! One authenticated HTTP/1.1 request per connection. This API has no proxy,
//! browser, streaming-upload, or pipelining mode. Never echo request headers.
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

const HEAD_LIMIT: usize = 16 * 1024;
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(5);
type Failure = (u16, &'static str);
const MALFORMED: Failure = (400, "HTTP 请求格式无效");
const TIMEOUT: Failure = (408, "接收 HTTP 请求超时");
const HEAD_TOO_LARGE: Failure = (431, "HTTP 请求头过大");
const UNAUTHORIZED: Failure = (401, "需要有效的本机 HTTP 令牌");

pub(super) struct Request {
    pub method: String,
    pub target: String,
    pub body: Vec<u8>,
    pub last_event_id: Option<String>,
}

fn receive(stream: &mut TcpStream, buf: &mut [u8], deadline: Instant) -> Result<usize, Failure> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(TIMEOUT);
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|_| TIMEOUT)?;
        match stream.read(buf) {
            Ok(_) if Instant::now() >= deadline => return Err(TIMEOUT),
            Ok(0) => return Err(MALFORMED),
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(TIMEOUT);
            }
            Err(_) => return Err(MALFORMED),
        }
    }
}

fn field<'a>(headers: &[httparse::Header<'a>], name: &str) -> Result<Option<&'a str>, Failure> {
    let mut matches = headers.iter().filter(|h| h.name.eq_ignore_ascii_case(name));
    let Some(header) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err((400, "请求头字段重复"));
    }
    Ok(Some(
        std::str::from_utf8(header.value).map_err(|_| MALFORMED)?,
    ))
}

fn authorized(value: &str, token: &str) -> bool {
    let Some((scheme, supplied)) = value.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("Bearer")
        || !(32..=96).contains(&token.len())
        || supplied.len() != token.len()
    {
        return false;
    }
    // Compare every byte and make the entire accumulator observable.
    let diff = supplied
        .bytes()
        .zip(token.bytes())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b));
    std::hint::black_box(diff) == 0
}

fn json_type(value: &str) -> bool {
    let mut parts = value.split(';').map(str::trim);
    if !parts
        .next()
        .unwrap_or_default()
        .eq_ignore_ascii_case("application/json")
    {
        return false;
    }
    let Some(param) = parts.next() else {
        return true;
    };
    let Some((key, charset)) = param.split_once('=') else {
        return false;
    };
    parts.next().is_none()
        && key.trim().eq_ignore_ascii_case("charset")
        && (charset.trim().eq_ignore_ascii_case("utf-8")
            || charset.trim().eq_ignore_ascii_case("\"utf-8\""))
}

fn parse(head: &[u8], port: u16, token: &str) -> Result<(Request, bool), Failure> {
    let mut slots = [httparse::EMPTY_HEADER; 64];
    let mut raw = httparse::Request::new(&mut slots);
    match raw.parse(head) {
        Ok(httparse::Status::Complete(n)) if n == head.len() => {}
        Err(httparse::Error::TooManyHeaders) => return Err(HEAD_TOO_LARGE),
        _ => return Err(MALFORMED),
    }
    if raw.version != Some(1) {
        return Err((505, "仅支持 HTTP/1.1"));
    }
    let target = raw.path.ok_or(MALFORMED)?;
    if !target.starts_with('/') || target.starts_with("//") || target.contains(['#', '\\']) {
        return Err(MALFORMED);
    }
    let headers = raw.headers;
    if field(headers, "Host")? != Some(format!("127.0.0.1:{port}").as_str())
        || headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("Origin"))
    {
        return Err((403, "仅允许本机程序直接访问回环地址"));
    }
    if !authorized(field(headers, "Authorization")?.unwrap_or_default(), token) {
        return Err(UNAUTHORIZED);
    }
    if field(headers, "Transfer-Encoding")?.is_some()
        || field(headers, "Trailer")?.is_some()
        || field(headers, "Upgrade")?.is_some()
    {
        return Err((400, "不支持分块传输、尾部字段或协议切换"));
    }
    if field(headers, "Content-Encoding")?.is_some_and(|v| !v.eq_ignore_ascii_case("identity")) {
        return Err((415, "不支持压缩请求体"));
    }
    let method = raw.method.ok_or(MALFORMED)?;
    let length = match field(headers, "Content-Length")? {
        Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s
            .parse::<usize>()
            .ok()
            .filter(|n| *n <= litelist::ipc::REQUEST_LIMIT)
            .ok_or((413, "请求体超过 256 KiB"))?,
        Some(_) => return Err(MALFORMED),
        None if method == "GET" => 0,
        None if matches!(method, "POST" | "PATCH" | "PUT" | "DELETE") => {
            return Err((411, "请提供 Content-Length"));
        }
        None => return Err((405, "不支持此 HTTP 方法")),
    };
    match method {
        "GET" if length != 0 => return Err((400, "GET 请求不可附带请求体")),
        "GET" => {}
        "POST" | "PATCH" | "PUT" | "DELETE" => {
            if !json_type(field(headers, "Content-Type")?.unwrap_or_default()) {
                return Err((415, "写入仅接受 UTF-8 application/json"));
            }
            if length == 0 {
                return Err((400, "缺少 JSON 请求体"));
            }
        }
        _ => return Err((405, "不支持此 HTTP 方法")),
    }
    let expect = match field(headers, "Expect")? {
        None => false,
        Some(v) if length > 0 && v.eq_ignore_ascii_case("100-continue") => true,
        _ => return Err((417, "不支持此 Expect 请求头")),
    };
    let last_event_id = field(headers, "Last-Event-ID")?;
    if last_event_id
        .is_some_and(|s| s.is_empty() || s.len() > 128 || !s.bytes().all(|b| b.is_ascii_graphic()))
    {
        return Err((400, "事件游标无效"));
    }
    Ok((
        Request {
            method: method.to_owned(),
            target: target.to_owned(),
            body: vec![0; length],
            last_event_id: last_event_id.map(str::to_owned),
        },
        expect,
    ))
}

pub(super) fn read(stream: &mut TcpStream, port: u16, token: &str) -> Result<Request, Failure> {
    let deadline = Instant::now() + RECEIVE_TIMEOUT;
    let mut buf = [0u8; HEAD_LIMIT];
    let mut filled = 0;
    // Scan new bytes only. Parse once, even if the peer fragments every line.
    let end = 'headers: loop {
        if filled == buf.len() {
            return Err(HEAD_TOO_LARGE);
        }
        let start = filled;
        filled += receive(stream, &mut buf[filled..], deadline)?;
        for i in start..filled {
            if buf[i] == b'\n' {
                if i < 2 || buf[i - 1] != b'\r' {
                    return Err(MALFORMED);
                }
                if i >= 3 && &buf[i - 3..=i] == b"\r\n\r\n" {
                    break 'headers i + 1;
                }
            }
        }
    };
    let (mut request, expect) = parse(&buf[..end], port, token)?;
    let mut received = filled - end;
    if received > request.body.len() {
        return Err(MALFORMED);
    }
    request.body[..received].copy_from_slice(&buf[end..filled]);
    if expect && received == 0 {
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .map_err(|_| TIMEOUT)?;
    }
    while received < request.body.len() {
        received += receive(stream, &mut request.body[received..], deadline)?;
    }
    Ok(request)
}

const COMMON: &str =
    "Connection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n";

pub(super) fn respond(stream: &mut TcpStream, status: u16, reply: &Value) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "Error",
    };
    let extra = match status {
        401 => "WWW-Authenticate: Bearer realm=\"LiteList\"\r\n",
        429 => "Retry-After: 1\r\n",
        _ => "",
    };
    let body = serde_json::to_vec(reply)?;
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n{COMMON}{extra}Content-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)
}

pub(super) fn start_sse(stream: &mut TcpStream) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\n{COMMON}Content-Type: text/event-stream; charset=utf-8\r\n\r\n"
    );
    stream.write_all(head.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Shutdown, TcpListener};

    const TOKEN: &str = "local-automation_TOKEN0123456789abcd";
    fn head(method: &str, extra: &str) -> String {
        format!(
            "{method} /api/v1/tasks HTTP/1.1\r\nHost: 127.0.0.1:1234\r\nAuthorization: Bearer {TOKEN}\r\n{extra}\r\n"
        )
    }
    fn rejected(header: String, expected: u16) {
        let error = parse(header.as_bytes(), 1234, TOKEN)
            .err()
            .expect("request accepted");
        assert_eq!(error.0, expected);
        assert!(!error.1.contains(TOKEN));
    }
    fn pair() -> (TcpStream, TcpStream) {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(RECEIVE_TIMEOUT)).unwrap();
        (client, server.accept().unwrap().0)
    }

    #[test]
    fn request_requires_unambiguous_loopback_host_and_bearer_credentials() {
        let h = head("GET", "Last-Event-ID: deployed-72\r\n");
        let (req, expect) = parse(h.as_bytes(), 1234, TOKEN).unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.target, "/api/v1/tasks");
        assert_eq!(req.last_event_id.as_deref(), Some("deployed-72"));
        assert!(req.body.is_empty() && !expect);
        rejected(h.replace("127.0.0.1:1234", "localhost:1234"), 403);
        rejected(h.replace(":1234", ":1235"), 403);
        rejected(h.replace("Bearer", "Basic"), 401);
        rejected(h.replace("abcd", "abce"), 401);
        rejected(h.replace("Authorization:", "X-Authorization:"), 401);
        rejected(h.replace("/api/v1/tasks", "http://127.0.0.1:1234/"), 400);
        rejected(h.replace("HTTP/1.1", "HTTP/1.0"), 505);
        rejected(head("GET", "oRiGiN: null\r\n"), 403);
        rejected(head("GET", "host: 127.0.0.1:1234\r\n"), 400);
        rejected(head("GET", "AUTHORIZATION: Bearer fake\r\n"), 400);
        rejected(head("GET", "Last-Event-ID: a\r\nLast-Event-ID: b\r\n"), 400);
        rejected(
            head("GET", &format!("Last-Event-ID: {}\r\n", "a".repeat(129))),
            400,
        );
        rejected(head("GET", &"X-Extra: value\r\n".repeat(63)), 431);
    }

    #[test]
    fn bounded_json_writes_reject_ambiguous_framing_before_receiving_body() {
        let valid = head(
            "PATCH",
            "Content-type: Application/JSON; charset=\"UTF-8\"\r\nContent-Length: 2\r\n",
        );
        assert!(parse(valid.as_bytes(), 1234, TOKEN).is_ok());
        rejected(valid.replace("UTF-8", "utf-16"), 415);
        rejected(valid.replace("Length: 2", "Length: 262145"), 413);
        rejected(valid.replace("Length: 2", "Length: +2"), 400);
        rejected(
            valid.replace("Length: 2", "Length: 2\r\ncontent-length: 2"),
            400,
        );
        rejected(
            valid.replace("Length: 2", "Length: 2\r\nTransfer-Encoding: chunked"),
            400,
        );
        rejected(head("GET", "Content-Length: 1\r\n"), 400);
        rejected(head("GET", "Expect: unsupported\r\n"), 417);
        rejected(
            head("POST", "Content-Length: 2\r\nContent-Type: text/plain\r\n"),
            415,
        );
        rejected(head("DELETE", ""), 411);
    }

    #[test]
    fn expect_continue_reads_exact_utf8_body_and_closes_after_one_response() {
        let (mut client, mut server) = pair();
        let body = r#"{"text":"协作🌟"}"#;
        let h = head(
            "POST",
            &format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\nExpect: 100-continue\r\n",
                body.len()
            ),
        );
        client.write_all(h.as_bytes()).unwrap();
        let peer = std::thread::spawn(move || {
            let mut interim = [0; 25];
            client.read_exact(&mut interim).unwrap();
            assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
            client.write_all(body.as_bytes()).unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            response
        });
        let req = read(&mut server, 1234, TOKEN).unwrap();
        assert_eq!(req.body, body.as_bytes());
        respond(
            &mut server,
            200,
            &serde_json::from_slice(&req.body).unwrap(),
        )
        .unwrap();
        drop(server);
        let response = peer.join().unwrap();
        let (headers, received) = response.split_once("\r\n\r\n").unwrap();
        assert_eq!(received, body);
        assert!(headers.contains(&format!("Content-Length: {}", body.len())));
        assert!(headers.contains("Connection: close"));
        assert!(headers.contains("Cache-Control: no-store"));
    }

    #[test]
    fn truncated_and_oversized_requests_and_expired_deadlines_fail() {
        for (wire, status) in [
            (head("GET", "").replace("\r\n", "\n"), 400),
            (
                head(
                    "POST",
                    "Content-Type: application/json\r\nContent-Length: 3\r\n",
                ) + "{}",
                400,
            ),
            ("x".repeat(HEAD_LIMIT), 431),
        ] {
            let (mut client, mut server) = pair();
            client.write_all(wire.as_bytes()).unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            assert_eq!(read(&mut server, 1234, TOKEN).err().unwrap().0, status);
        }
        let (_client, mut server) = pair();
        assert_eq!(
            receive(&mut server, &mut [0u8; 1], Instant::now()),
            Err(TIMEOUT)
        );
    }

    #[test]
    fn response_headers_distinguish_unauthorized_from_event_stream() {
        for sse in [false, true] {
            let (mut client, mut server) = pair();
            if sse {
                start_sse(&mut server).unwrap();
            } else {
                respond(&mut server, 401, &serde_json::json!({"success":false})).unwrap();
            }
            drop(server);
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.contains("\r\n\r\n"));
            assert!(!response.contains("Access-Control-Allow-Origin"));
            if sse {
                assert!(response.contains("Content-Type: text/event-stream"));
                assert!(!response.contains("Content-Length"));
            } else {
                assert!(response.contains("WWW-Authenticate: Bearer"));
                assert!(response.starts_with("HTTP/1.1 401"));
            }
        }
    }
}
