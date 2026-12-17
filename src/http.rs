//! Opt-in loopback HTTP API. Only the desktop dispatcher touches the live model.
mod routes;
mod transport;
use crate::{agent::Permissions, events::Feed};
use litelist::ipc::Incoming;
use serde_json::json;
use std::{
    io::{self, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_CLIENTS: usize = 8;
const MAX_STREAMS: usize = 4;

struct Config {
    port: u16,
    token: String,
    permissions: Permissions,
    events: bool,
}
pub struct Endpoint {
    config: Config,
    listener: TcpListener,
}
impl Endpoint {
    pub fn events(&self) -> bool {
        self.config.events
    }
    pub fn startup(permissions: Permissions) -> Result<Option<Self>, String> {
        let mut port = None;
        let mut events = false;
        let mut args = std::env::args_os().skip(1);
        while let Some(flag) = args.next() {
            if flag == "--http-port" {
                if port.is_some() {
                    return Err("请只指定一次 --http-port".into());
                }
                port = Some(
                    args.next()
                        .and_then(|v| v.to_str()?.parse::<u16>().ok())
                        .ok_or("请指定 0 到 65535 的本机端口")?,
                );
            } else if flag == "--http-events" {
                events = true;
            }
        }
        match (port, permissions.enabled()) {
            (None, false) if !events => return Ok(None),
            (Some(_), true) => {}
            _ => {
                return Err(
                    "本机 HTTP 需要 --http-port 和明确的 --http-access 或 --http-notes 权限".into(),
                );
            }
        }
        let token = std::env::var("LITELIST_HTTP_TOKEN").unwrap_or_default();
        if !(32..=96).contains(&token.len())
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Err("请在环境变量 LITELIST_HTTP_TOKEN 中设置独立的 32 至 96 位随机令牌，只使用字母、数字、短横线或下划线".into());
        }
        // Reserve the endpoint before enabling a persistent event history.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port.unwrap()))
            .map_err(|e| format!("无法监听本机 HTTP 端口，请检查端口是否被占用。{e}"))?;
        let config = Config {
            port: listener.local_addr().map_err(|e| e.to_string())?.port(),
            token,
            permissions,
            events,
        };
        Ok(Some(Self { config, listener }))
    }
}
pub struct Server {
    pub port: u16,
    pub permissions: Permissions,
    requests: mpsc::Receiver<Incoming>,
    shared: Arc<Shared>,
    listener: Option<JoinHandle<()>>,
}
struct Shared {
    config: Config,
    events: Feed,
    stopping: AtomicBool,
    streams: AtomicUsize,
    clients: Mutex<Vec<(u64, TcpStream)>>,
    tx: mpsc::SyncSender<Incoming>,
    wake: Box<dyn Fn() + Send + Sync>,
    rate: Mutex<(Instant, u32)>,
}
impl Server {
    pub fn start(
        endpoint: Endpoint,
        events: Feed,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let Endpoint {
            config,
            listener: socket,
        } = endpoint;
        let (tx, requests) = mpsc::sync_channel(MAX_CLIENTS);
        let shared = Arc::new(Shared {
            config,
            events,
            stopping: AtomicBool::new(false),
            streams: AtomicUsize::new(0),
            clients: Mutex::new(Vec::new()),
            tx,
            wake: Box::new(wake),
            rate: Mutex::new((Instant::now(), 0)),
        });
        let listener = thread::Builder::new()
            .name("LiteList HTTP".into())
            .spawn({
                let shared = shared.clone();
                move || shared.accept(socket)
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            port: shared.config.port,
            permissions: shared.config.permissions,
            shared,
            requests,
            listener: Some(listener),
        })
    }
    pub fn try_recv(&self) -> Option<Incoming> {
        self.requests.try_recv().ok()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        // Interrupt blocking accept without polling the socket when idle.
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let wake = TcpStream::connect_timeout(&address, Duration::from_millis(100));
        if let Some(listener) = self.listener.take()
            && (wake.is_ok() || listener.is_finished())
        {
            let _ = listener.join();
        }
        for (_, stream) in self.shared.clients.lock().unwrap().iter() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}
impl Shared {
    fn stopped(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
    fn accept(self: Arc<Self>, socket: TcpListener) {
        let mut serial = 0u64;
        while !self.stopped() {
            let (mut stream, peer) = match socket.accept() {
                Ok(v) => v,
                Err(_) => {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
            };
            if self.stopped() {
                break;
            }
            if peer.ip() != Ipv4Addr::LOCALHOST
                || stream
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .is_err()
            {
                continue;
            }
            let Ok(handle) = stream.try_clone() else {
                continue;
            };
            serial = serial.wrapping_add(1);
            let id = serial;
            {
                let mut clients = self.clients.lock().unwrap();
                if self.stopped() {
                    break;
                }
                if clients.len() >= MAX_CLIENTS {
                    continue;
                }
                clients.push((id, handle));
            }
            let owner = self.clone();
            if thread::Builder::new()
                .name("LiteList HTTP request".into())
                .spawn(move || {
                    let _ = owner.serve(&mut stream);
                    owner.forget(id);
                })
                .is_err()
            {
                self.forget(id);
            }
        }
    }
    fn forget(&self, id: u64) {
        self.clients.lock().unwrap().retain(|(n, _)| *n != id);
    }
    fn serve(&self, stream: &mut TcpStream) -> io::Result<()> {
        let req = match transport::read(stream, self.config.port, &self.config.token) {
            Ok(r) => r,
            Err((status, message)) => return fail(stream, status, message),
        };
        if self.stopped() {
            return Ok(());
        }
        {
            let mut rate = self.rate.lock().unwrap();
            if rate.0.elapsed() >= Duration::from_secs(1) {
                *rate = (Instant::now(), 0);
            }
            if rate.1 >= 60 {
                drop(rate);
                return fail(stream, 429, "请求过于频繁");
            }
            rate.1 += 1;
        }
        if req.target == "/api/v1/events" {
            if req.method != "GET" {
                return fail(stream, 405, "事件订阅只接受 GET");
            }
            if !self.config.events {
                return fail(stream, 403, "未允许事件订阅");
            }
            if self
                .streams
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < MAX_STREAMS).then_some(n + 1)
                })
                .is_err()
            {
                return fail(stream, 429, "订阅已达上限");
            }
            let result = self.subscribe(stream, req.last_event_id);
            self.streams.fetch_sub(1, Ordering::Release);
            return result;
        }
        let request = match routes::route(&req.method, &req.target, &req.body) {
            Ok(v) => v,
            Err((status, message)) => return fail(stream, status, message),
        };
        let wire = request.to_string();
        if wire.contains(&self.config.token) {
            return fail(stream, 400, "请勿在请求参数中使用 HTTP 访问令牌");
        }
        if wire.len() > litelist::ipc::REQUEST_LIMIT {
            return fail(stream, 413, "请求过大");
        }
        let (reply, rx) = mpsc::channel();
        let incoming = Incoming {
            client: "http",
            request,
            reply,
            deadline: Instant::now() + Duration::from_secs(15),
        };
        if self.tx.try_send(incoming).is_err() {
            return fail(stream, 503, "桌面端正忙");
        }
        (self.wake)();
        match rx.recv_timeout(Duration::from_secs(25)) {
            Ok(result) => transport::respond(stream, routes::status(&result), &result),
            Err(_) => fail(stream, 504, "等待保存超时，请使用原请求 ID 重试"),
        }
    }
    fn subscribe(&self, stream: &mut TcpStream, mut last: Option<String>) -> io::Result<()> {
        transport::start_sse(stream)?;
        let mut heartbeat = Instant::now();
        while !self.stopped() {
            let Some((data, cursor)) = self.events.next(
                last.as_deref(),
                self.config.permissions,
                Duration::from_secs(1),
            ) else {
                break;
            };
            if self.stopped() {
                break;
            }
            if !data.is_empty() {
                stream.write_all(data.as_bytes())?;
                heartbeat = Instant::now();
            } else if heartbeat.elapsed() >= Duration::from_secs(3) {
                stream.write_all(b": keep-alive\n\n")?;
                heartbeat = Instant::now();
            }
            last = Some(cursor);
        }
        Ok(())
    }
}
fn fail(stream: &mut TcpStream, status: u16, message: &str) -> io::Result<()> {
    let code = match status {
        401 => "unauthorized",
        403 => "permission_denied",
        404 => "not_found",
        405 => "method_not_allowed",
        408 | 504 => "timeout",
        413 | 431 => "too_large",
        415 => "unsupported_media_type",
        429 => "rate_limited",
        503 => "unavailable",
        _ => "invalid_arguments",
    };
    transport::respond(
        stream,
        status,
        &json!({"success":false,"error":{"code":code,"message":message}}),
    )
}
