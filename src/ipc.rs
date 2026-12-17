//! Local, single-request RPC between LiteList and its console companions.
//! Wire format: u32 little-endian byte count + UTF-8 JSON, then the same for
//! the reply. A final client ACK lets us disconnect without a blocking flush.

use serde_json::Value;
use std::{
    ffi::OsString,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::{IO::*, Pipes::*, Threading::*},
};

pub const REQUEST_LIMIT: usize = 256 * 1024;
pub const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;
const WORKERS: usize = 4;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const UI_TIMEOUT: Duration = Duration::from_secs(15);
const REPLY_TIMEOUT: Duration = Duration::from_secs(25);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // Every caller passes a newly opened CloseHandle-compatible object.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

fn event() -> io::Result<OwnedHandle> {
    owned(unsafe { CreateEventW(null(), 1, 0, null()) })
}

// TokenLogonSid returns a single group followed by its SID, in the caller's
// buffer. Use the logon SID rather than account-wide access across sessions.
fn logon_sid(process: HANDLE) -> io::Result<String> {
    #[repr(C)]
    struct Logon {
        groups: TOKEN_GROUPS,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut data = Logon {
        groups: TOKEN_GROUPS::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let mut handle = null_mut();
    let mut len = 0;
    let mut text = null_mut();
    unsafe {
        if OpenProcessToken(process, TOKEN_QUERY, &mut handle) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = owned(handle)?;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenLogonSid,
            (&raw mut data).cast(),
            size_of::<Logon>() as u32,
            &mut len,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        if data.groups.GroupCount != 1 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if ConvertSidToStringSidW(data.groups.Groups[0].Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        // The API allocates a NUL-terminated SID string with LocalAlloc.
        let mut n = 0;
        while *text.add(n) != 0 {
            n += 1;
        }
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
        LocalFree(text.cast());
        Ok(sid)
    }
}

struct Endpoint {
    sid: String,
    name: Vec<u16>,
    parent: PathBuf,
}

impl Endpoint {
    fn new(dir: &Path) -> io::Result<Self> {
        let sid = logon_sid(unsafe { GetCurrentProcess() })?;
        let mut hash = DefaultHasher::new();
        sid.hash(&mut hash);
        dir.to_string_lossy().to_lowercase().hash(&mut hash);
        let name = wide(&format!(r"\\.\pipe\LiteList-v1-{:016x}", hash.finish()));
        let mut parent = std::env::current_exe()?;
        parent.pop();
        Ok(Self { sid, name, parent })
    }

    fn listen(&self, first: bool) -> io::Result<OwnedHandle> {
        let sddl = wide(&format!("D:P(A;;GRGW;;;{})", self.sid));
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION,
                &mut sa.lpSecurityDescriptor,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            // Pre-create every instance. Never attach to an existing server.
            let result = owned(CreateNamedPipeW(
                self.name.as_ptr(),
                PIPE_ACCESS_DUPLEX
                    | FILE_FLAG_OVERLAPPED
                    | if first {
                        FILE_FLAG_FIRST_PIPE_INSTANCE
                    } else {
                        0
                    },
                PIPE_REJECT_REMOTE_CLIENTS | PIPE_TYPE_BYTE,
                WORKERS as u32,
                16384,
                16384,
                0,
                &sa,
            ));
            LocalFree(sa.lpSecurityDescriptor);
            result
        }
    }

    fn open(&self) -> io::Result<OwnedHandle> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // No impersonation rights, even if a different process has
            // claimed the name before the desktop application started.
            let pipe = unsafe {
                owned(CreateFileW(
                    self.name.as_ptr(),
                    FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    null_mut(),
                ))
            };
            match pipe {
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                        && Instant::now() < deadline =>
                unsafe {
                    WaitNamedPipeW(self.name.as_ptr(), 100);
                },
                result => return result,
            }
        }
    }

    // Establish the caller type from the peer's process, never from its JSON.
    // This guards against accidental cross-wiring and name squatting. It is
    // not a sandbox against untrusted code running as the same Windows user.
    fn peer(&self, pipe: HANDLE, server: bool) -> io::Result<&'static str> {
        let mut pid = 0;
        let ok = unsafe {
            if server {
                GetNamedPipeServerProcessId(pipe, &mut pid)
            } else {
                GetNamedPipeClientProcessId(pipe, &mut pid)
            }
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let process = owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
        if logon_sid(process.as_raw_handle())? != self.sid {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut path = vec![0u16; 32768];
        let mut len = path.len() as u32;
        if unsafe {
            QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &mut len)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let path = PathBuf::from(OsString::from_wide(&path[..len as usize]));
        #[cfg(test)]
        if pid == std::process::id() {
            return Ok(if server { "desktop" } else { "cli" });
        }
        if !path
            .parent()
            .is_some_and(|p| p.as_os_str().eq_ignore_ascii_case(self.parent.as_os_str()))
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let name = path
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or_default();
        match (server, name.to_ascii_lowercase().as_str()) {
            (true, "litelist.exe") => Ok("desktop"),
            (false, "litelist-cli.exe") => Ok("cli"),
            (false, "litelist-mcp.exe") => Ok("mcp"),
            _ => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }
}

pub struct Incoming {
    pub request: Value,
    pub client: &'static str,
    pub reply: mpsc::Sender<Value>,
    pub deadline: Instant,
}

struct Channel {
    pipe: OwnedHandle,
    signal: OwnedHandle,
    stop: OwnedHandle,
}
impl Channel {
    // Only one overlapped operation is active per channel. The caller borrows
    // its buffer until this function returns, including cancellation cleanup.
    fn io(
        &self,
        timeout: Duration,
        operation: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
    ) -> io::Result<usize> {
        let raw = self.pipe.as_raw_handle();
        let signal = self.signal.as_raw_handle();
        let stop = self.stop.as_raw_handle();
        let mut ov = OVERLAPPED {
            hEvent: signal,
            ..Default::default()
        };
        let mut count = 0;
        unsafe {
            if ResetEvent(signal) == 0 {
                return Err(io::Error::last_os_error());
            }
            if operation(raw, &mut ov) == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                    return Err(e);
                }
                let wait = WaitForMultipleObjects(
                    2,
                    [signal, stop].as_ptr(),
                    0,
                    timeout.as_millis().min((u32::MAX - 1) as u128) as u32,
                );
                if wait != WAIT_OBJECT_0 {
                    // CancelIoEx only requests cancellation. Drain the operation
                    // before dropping either the stack OVERLAPPED or its buffer.
                    CancelIoEx(raw, &ov);
                    GetOverlappedResult(raw, &ov, &mut count, 1);
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
            if GetOverlappedResult(raw, &ov, &mut count, 1) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(count as usize)
    }
    fn recv(&self, buf: &mut [u8], end: Instant) -> io::Result<()> {
        let mut offset = 0;
        while offset < buf.len() {
            let timeout = end
                .checked_duration_since(Instant::now())
                .ok_or(io::ErrorKind::TimedOut)?;
            let part = &mut buf[offset..];
            let n = self.io(timeout, |h, ov| unsafe {
                ReadFile(h, part.as_mut_ptr(), part.len() as u32, null_mut(), ov)
            })?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            offset += n;
        }
        Ok(())
    }
    fn send(&self, buf: &[u8]) -> io::Result<()> {
        let n = self.io(IO_TIMEOUT, |h, ov| unsafe {
            WriteFile(h, buf.as_ptr(), buf.len() as u32, null_mut(), ov)
        })?;
        if n != buf.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }
    fn read(&self, limit: usize, timeout: Duration) -> io::Result<Value> {
        let end = Instant::now() + timeout;
        let mut header = [0u8; 4];
        self.recv(&mut header, end)?;
        let len = u32::from_le_bytes(header) as usize;
        if len == 0 || len > limit {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = vec![0; len];
        self.recv(&mut bytes, end)?;
        serde_json::from_slice(&bytes).map_err(Into::into)
    }
    fn write(&self, v: &Value, limit: usize) -> io::Result<()> {
        let data = serde_json::to_vec(v)?;
        if data.len() > limit {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.send(&(data.len() as u32).to_le_bytes())?;
        self.send(&data)
    }
    fn serve(
        &self,
        endpoint: &Endpoint,
        tx: &mpsc::SyncSender<Incoming>,
        wake: &impl Fn(),
    ) -> io::Result<()> {
        match self.io(Duration::from_secs(3600), |h, ov| unsafe {
            ConnectNamedPipe(h, ov)
        }) {
            Err(e) if e.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) => return Err(e),
            _ => {}
        }
        let client = endpoint.peer(self.pipe.as_raw_handle(), false)?;
        let request = self.read(REQUEST_LIMIT, IO_TIMEOUT)?;
        let (reply, rx) = mpsc::channel();
        let deadline = Instant::now() + UI_TIMEOUT;
        tx.try_send(Incoming {
            request,
            client,
            reply,
            deadline,
        })
        .map_err(|_| io::ErrorKind::BrokenPipe)?;
        wake();
        while Instant::now() < deadline && !self.stopped() {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(response) => {
                    self.write(&response, RESPONSE_LIMIT)?;
                    return self.recv(&mut [0], Instant::now() + IO_TIMEOUT);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                _ => {}
            }
        }
        Err(io::ErrorKind::TimedOut.into())
    }
    fn stopped(&self) -> bool {
        unsafe { WaitForSingleObject(self.stop.as_raw_handle(), 0) != WAIT_TIMEOUT }
    }
}
pub struct Server {
    requests: mpsc::Receiver<Incoming>,
    stop: OwnedHandle,
    threads: Vec<JoinHandle<()>>,
}
impl Server {
    pub fn start(dir: &Path, wake: impl Fn() + Send + Sync + 'static) -> Result<Self, String> {
        Self::listen(dir, wake).map_err(|e| format!("无法开启本地接口：{e}"))
    }
    fn listen(dir: &Path, wake: impl Fn() + Send + Sync + 'static) -> io::Result<Self> {
        let endpoint = Arc::new(Endpoint::new(dir)?);
        let wake = Arc::new(wake);
        let (tx, requests) = mpsc::sync_channel(WORKERS);
        let mut server = Self {
            requests,
            stop: event()?,
            threads: Vec::new(),
        };
        for i in 0..WORKERS {
            let channel = Channel {
                pipe: endpoint.listen(i == 0)?,
                signal: event()?,
                stop: server.stop.try_clone()?,
            };
            let (endpoint, tx, wake) = (endpoint.clone(), tx.clone(), wake.clone());
            let worker = thread::Builder::new()
                .name("LiteList IPC".into())
                .spawn(move || {
                    while !channel.stopped() {
                        let _ = channel.serve(&endpoint, &tx, &*wake);
                        unsafe {
                            DisconnectNamedPipe(channel.pipe.as_raw_handle());
                        }
                    }
                })?;
            server.threads.push(worker);
        }
        Ok(server)
    }
    pub fn try_recv(&self) -> Option<Incoming> {
        self.requests.try_recv().ok()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        unsafe {
            SetEvent(self.stop.as_raw_handle());
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}
pub fn call(dir: &Path, request: &Value) -> Result<Value, String> {
    let connect = || -> io::Result<Channel> {
        let ep = Endpoint::new(dir)?;
        let pipe = ep.open()?;
        ep.peer(pipe.as_raw_handle(), true)?;
        Ok(Channel {
            pipe,
            signal: event()?,
            stop: event()?,
        })
    };
    let channel = connect().map_err(|e| {
        format!("未连接到 LiteList，请启动同目录的 LiteList.exe 并在菜单启用对应入口，检查数据目录是否一致。{e}")
    })?;
    channel
        .write(request, REQUEST_LIMIT)
        .map_err(|e| format!("发送失败（单次请求上限 256 KiB）：{e}"))?;
    let reply = channel
        .read(RESPONSE_LIMIT, REPLY_TIMEOUT)
        .map_err(|e| format!("响应失败，写入结果未知，请用原 request_id 重试。{e}"))?;
    let _ = channel.send(&[1]);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn start() -> (PathBuf, Server, mpsc::Receiver<()>) {
        let dir = std::env::temp_dir().join(crate::client::request_id());
        let (tx, rx) = mpsc::channel();
        let server = Server::start(&dir, move || {
            let _ = tx.send(());
        })
        .unwrap();
        (dir, server, rx)
    }

    #[test]
    fn round_trip_beyond_pipe_buffers_and_prevent_duplicate_server() {
        let (dir, server, rx) = start();
        assert!(Server::start(&dir, || {}).is_err());
        let request = json!({"text":"消息".repeat(15000)});
        let response = json!({"data":"x".repeat(500_000)});
        thread::scope(|scope| {
            let worker = scope.spawn(|| call(&dir, &request));
            rx.recv_timeout(IO_TIMEOUT).unwrap();
            let incoming = server.try_recv().unwrap();
            assert_eq!(incoming.client, "cli");
            assert_eq!(incoming.request, request);
            incoming.reply.send(response.clone()).unwrap();
            assert_eq!(worker.join().unwrap().unwrap(), response);
        });
        assert!(call(&dir, &json!({"text":"x".repeat(REQUEST_LIMIT)})).is_err());
        assert!(server.try_recv().is_none());
    }

    #[test]
    fn shutdown_cancels_idle_connections_and_inflight_requests() {
        let (dir, server, rx) = start();
        let ep = Endpoint::new(&dir).unwrap();
        let idle = ep.open().unwrap();
        thread::scope(|scope| {
            let worker = scope.spawn(|| call(&dir, &json!({})));
            rx.recv_timeout(IO_TIMEOUT).unwrap();
            let _held = server.try_recv().unwrap();
            let now = Instant::now();
            drop(server);
            assert!(now.elapsed() < Duration::from_secs(2));
            assert!(worker.join().unwrap().is_err());
        });
        drop(idle);
        assert!(Server::start(&dir, || {}).is_ok());
    }
}
