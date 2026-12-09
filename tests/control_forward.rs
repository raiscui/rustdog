#![cfg(unix)]

//! 端口转发端到端 (specs/rdog-port-forward-plan.md §验证矩阵)。
//!
//! 全部走真实二进制 + 真实 socket: 一个真 HTTP 服务、一个 CDP 形态的 websocket 回显
//! 服务, 经 `rdog forward` 访问。判据是**字节与原文一致 / 双向帧真的通**, 不是「帧能解析」。

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[path = "support/child_guard.rs"]
mod child_guard;

use child_guard::ChildGuard;

#[path = "support/test_ports.rs"]
mod test_ports;

use test_ports::allocate_tcp_port;

#[path = "support/rdog_binary.rs"]
mod rdog_binary;

use rdog_binary::rdog_binary_path;

// ---------------------------------------------------------------------------
// 夹具: 隔离 HOME + 真服务
// ---------------------------------------------------------------------------

/// 隔离 HOME: `rdog forward` 的状态快照写在 `~/.rdog/forward/`, 不能碰真实用户目录。
fn test_isolated_home() -> PathBuf {
    use std::sync::OnceLock;
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let base = PathBuf::from("/tmp");
        let base = if base.is_dir() {
            base
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!("rdog-forward-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("isolated home should create");
        dir
    })
    .clone()
}

fn spawn_control_daemon(port: u16) -> Child {
    Command::new(rdog_binary_path())
        .arg("daemon")
        .env("HOME", test_isolated_home())
        .env("RDOG_ZENOH__ENABLED", "false")
        .env("RDOG_OBSERVATION__DURABLE_ENABLED", "false")
        .env("RDOG_DAEMON__RETRY_SECONDS", "1")
        .env("RDOG_OUTBOUND__ENABLED", "false")
        .env("RDOG_INBOUND__ENABLED", "true")
        .env("RDOG_INBOUND__HOST", "127.0.0.1")
        .env("RDOG_INBOUND__PORT", port.to_string())
        .env("RDOG_INBOUND__SHELL", "/bin/sh")
        .env("RDOG_INBOUND__MODE", "control")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(if std::env::var_os("RDOG_TEST_DAEMON_STDERR").is_some() {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .spawn()
        .expect("daemon should start")
}

fn is_listening(port: u16) -> bool {
    TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse().expect("addr"),
        Duration::from_millis(200),
    )
    .is_ok()
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut check: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    check()
}

fn wait_listening(port: u16, timeout: Duration) -> bool {
    wait_until(timeout, || is_listening(port))
}

fn wait_not_listening(port: u16, timeout: Duration) -> bool {
    wait_until(timeout, || !is_listening(port))
}

/// 一个最小 HTTP/1.1 服务: 定长 body + 自定义响应头。
struct HttpServer {
    port: u16,
    body: Vec<u8>,
    stop: Arc<AtomicBool>,
}

impl HttpServer {
    fn start(body: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("http server should bind");
        listener
            .set_nonblocking(true)
            .expect("http server should set nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_body = body.clone();
        thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        // macOS/BSD 会把监听 socket 的 O_NONBLOCK 继承给 accept 出来的
                        // socket (Linux 不会); 不显式清掉, 这里 1 MiB 的 write_all 会
                        // 在 327 KB 处报 EAGAIN (os error 35)。
                        let _ = socket.set_nonblocking(false);
                        let body = thread_body.clone();
                        thread::spawn(move || serve_http(&mut socket, &body));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            }
        });
        Self { port, body, stop }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn serve_http(socket: &mut TcpStream, body: &[u8]) {
    let trace = http_trace();
    let mut reader = BufReader::new(match socket.try_clone() {
        Ok(clone) => clone,
        Err(_) => return,
    });
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let mut header = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            header.push_str(&line);
        }
        let path = request_line.split_whitespace().nth(1).unwrap_or("/").to_owned();
        let payload: Vec<u8> = if path.starts_with("/big") {
            body.to_vec()
        } else {
            format!("{{\"path\":\"{path}\",\"ok\":true}}").into_bytes()
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Smoke: yes\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        );
        if let Err(err) = socket.write_all(response.as_bytes()) {
            push_trace(&trace, format!("server head write failed: {err}"));
            return;
        }
        if let Err(err) = socket.write_all(&payload) {
            push_trace(
                &trace,
                format!("server body write failed after {} bytes: {err}", payload.len()),
            );
            return;
        }
        let _ = socket.flush();
    }
    push_trace(&trace, "server loop ended (peer EOF or error)".to_owned());
}

fn http_trace() -> Arc<Mutex<String>> {
    use std::sync::OnceLock;
    static TRACE: OnceLock<Arc<Mutex<String>>> = OnceLock::new();
    Arc::clone(TRACE.get_or_init(|| Arc::new(Mutex::new(String::new()))))
}

fn push_trace(trace: &Arc<Mutex<String>>, line: String) {
    if let Ok(mut text) = trace.lock() {
        text.push_str(&line);
        text.push('\n');
    }
}

/// CDP 形态的 websocket 回显服务: 握手 + 文本帧原样大写回显 + close 收尾。
struct WebSocketEchoServer {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl WebSocketEchoServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("ws server should bind");
        listener
            .set_nonblocking(true)
            .expect("ws server should set nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((socket, _)) => {
                        let _ = socket.set_nonblocking(false);
                        thread::spawn(move || serve_websocket(socket));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            }
        });
        Self { port, stop }
    }
}

impl Drop for WebSocketEchoServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn serve_websocket(mut socket: TcpStream) {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match socket.read(&mut byte) {
            Ok(0) | Err(_) => return,
            Ok(_) => head.push(byte[0]),
        }
    }
    let head_text = String::from_utf8_lossy(&head).to_string();
    let Some(key) = head_text
        .lines()
        .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
        .map(|value| value.trim().to_owned())
    else {
        return;
    };
    let accept = crate::websocket_accept_key(&key);
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if socket.write_all(response.as_bytes()).is_err() {
        return;
    }
    loop {
        let Some((opcode, payload)) = read_client_frame(&mut socket) else {
            return;
        };
        match opcode {
            0x8 => {
                let _ = socket.write_all(&[0x88, 0x00]);
                return;
            }
            0x1 | 0x2 => {
                let echoed: Vec<u8> = payload.to_ascii_uppercase();
                if write_server_frame(&mut socket, opcode, &echoed).is_err() {
                    return;
                }
            }
            _ => {}
        }
    }
}

fn read_client_frame(socket: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut header = [0_u8; 2];
    socket.read_exact(&mut header).ok()?;
    let opcode = header[0] & 0x0F;
    let masked = header[1] & 0x80 != 0;
    let mut len = (header[1] & 0x7F) as usize;
    if len == 126 {
        let mut ext = [0_u8; 2];
        socket.read_exact(&mut ext).ok()?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0_u8; 8];
        socket.read_exact(&mut ext).ok()?;
        len = u64::from_be_bytes(ext) as usize;
    }
    let mut mask = [0_u8; 4];
    if masked {
        socket.read_exact(&mut mask).ok()?;
    }
    let mut payload = vec![0_u8; len];
    socket.read_exact(&mut payload).ok()?;
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Some((opcode, payload))
}

fn write_server_frame(socket: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = vec![0x80 | opcode];
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else if payload.len() < 65_536 {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    socket.write_all(&frame)
}

fn websocket_accept_key(key: &str) -> String {
    use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    BASE64_STANDARD.encode(hasher.finalize())
}

// ---------------------------------------------------------------------------
// 转发进程
// ---------------------------------------------------------------------------

struct ForwardProcess {
    child: Child,
    forward_id: String,
    /// 客户端 stderr 的实时抄本: 断流类断言失败时要能说出 daemon / 客户端给的原因。
    diagnostics: Arc<Mutex<String>>,
}

impl ForwardProcess {
    fn diagnostics(&self) -> String {
        self.diagnostics
            .lock()
            .map(|text| text.clone())
            .unwrap_or_default()
    }
}

impl ForwardProcess {
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 起一条 `rdog forward <target> <remote> --listen 127.0.0.1:<listen_port>`。
///
/// 建立成功的判据是回执里拿到了 `forward_id` —— 与生产客户端用的是同一个信号。
fn spawn_forward(
    target_port: u16,
    remote: &str,
    listen_port: u16,
    extra_args: &[&str],
) -> (ForwardProcess, String) {
    let mut command = Command::new(rdog_binary_path());
    command
        .arg("forward")
        .arg(format!("127.0.0.1:{target_port}"))
        .arg(remote)
        .args(["--listen", &format!("127.0.0.1:{listen_port}")])
        .args(extra_args)
        .env("HOME", test_isolated_home())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn().expect("forward cli should start");
    let stdout = child.stdout.take().expect("stdout piped");
    let mut reader = BufReader::new(stdout);
    let mut receipt = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut forward_id = String::new();
    while Instant::now() < deadline {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                receipt.push_str(&line);
                if let Some(id) = extract_field(&line, "forward_id=") {
                    forward_id = id;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    // 回执之后仍要能读 stderr 诊断; 用独立线程把剩余输出吸走 (避免管道写满),
    // 同时留一份抄本给失败断言用。
    let diagnostics = Arc::new(Mutex::new(String::new()));
    if let Some(mut stderr) = child.stderr.take() {
        let collected = Arc::clone(&diagnostics);
        thread::spawn(move || {
            let mut buffer = [0_u8; 1024];
            while let Ok(len) = stderr.read(&mut buffer) {
                if len == 0 {
                    return;
                }
                if let Ok(mut text) = collected.lock() {
                    text.push_str(&String::from_utf8_lossy(&buffer[..len]));
                }
            }
        });
    }
    thread::spawn(move || {
        let mut sink = String::new();
        let _ = reader.read_to_string(&mut sink);
    });

    let process = ForwardProcess {
        child,
        forward_id: forward_id.clone(),
        diagnostics,
    };
    (process, receipt)
}

fn extract_field(line: &str, marker: &str) -> Option<String> {
    let start = line.find(marker)? + marker.len();
    let tail = &line[start..];
    let end = tail
        .find(|ch: char| ch == ')' || ch.is_whitespace())
        .unwrap_or(tail.len());
    Some(tail[..end].to_owned())
}

fn read_http_response(socket: &mut TcpStream) -> (String, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        match socket.read(&mut chunk) {
            Ok(0) => {
                push_trace(&http_trace(), format!("app read EOF after {} bytes", buffer.len()));
                break;
            }
            Ok(len) => {
                buffer.extend_from_slice(&chunk[..len]);
                if let Some(index) = find_headers_end(&buffer) {
                    let head = String::from_utf8_lossy(&buffer[..index]).to_string();
                    let length = content_length(&head).unwrap_or(0);
                    if buffer.len() >= index + length {
                        buffer.truncate(index + length);
                        return (head, buffer[index..].to_vec());
                    }
                }
            }
            Err(err) => {
                push_trace(&http_trace(), format!("app read error after {} bytes: {err}", buffer.len()));
                break;
            }
        }
    }
    let index = find_headers_end(&buffer).unwrap_or(buffer.len());
    (
        String::from_utf8_lossy(&buffer[..index]).to_string(),
        buffer[index.min(buffer.len())..].to_vec(),
    )
}

fn find_headers_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("content-length") {
            value.trim().parse().ok()
        } else {
            None
        }
    })
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

/// ① HTTP 往返 + ② 反向对照: 不开转发时同一个端口不可达。
#[test]
fn forward_should_carry_http_both_ways() {
    let body: Vec<u8> = (0..=255u8).cycle().take(1 << 20).collect();
    let server = HttpServer::start(body.clone());
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert!(
        wait_listening(daemon_port, Duration::from_secs(5)),
        "control daemon never listened"
    );

    let listen_port = allocate_tcp_port();
    // ② 反向对照: 转发还没建立时, 这个端口必须没人 listen。
    assert!(
        !is_listening(listen_port),
        "listen port {listen_port} should be free before the forward starts"
    );

    let (mut forward, receipt) =
        spawn_forward(daemon_port, &format!("127.0.0.1:{}", server.port), listen_port, &[]);
    assert!(
        !forward.forward_id.is_empty(),
        "forward receipt should carry a forward_id: {receipt}"
    );
    assert!(
        wait_listening(listen_port, Duration::from_secs(5)),
        "forward listener never came up: {receipt}"
    );

    let mut socket = TcpStream::connect(("127.0.0.1", listen_port)).expect("connect");
    socket
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("write request");
    let (head, payload) = read_http_response(&mut socket);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "status line: {head}");
    assert!(
        head.to_ascii_lowercase().contains("x-smoke: yes"),
        "custom header must survive the tunnel: {head}"
    );
    assert_eq!(
        String::from_utf8_lossy(&payload),
        "{\"path\":\"/hello\",\"ok\":true}"
    );

    // 大响应: 跨多个数据块, 逐字节一致。
    let mut socket = TcpStream::connect(("127.0.0.1", listen_port)).expect("connect");
    socket
        .write_all(b"GET /big HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("write request");
    let (_, payload) = read_http_response(&mut socket);
    assert_eq!(
        payload.len(),
        body.len(),
        "1 MiB body must arrive whole; forward stderr:\n{}\nserver trace:\n{}",
        forward.diagnostics(),
        http_trace().lock().map(|text| text.clone()).unwrap_or_default()
    );
    assert!(payload == body, "1 MiB body must be byte-identical");

    // keep-alive: 同一连接上的第二个请求也必须通。
    socket
        .write_all(b"GET /second HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("write second request");
    let (_, payload) = read_http_response(&mut socket);
    assert_eq!(
        String::from_utf8_lossy(&payload),
        "{\"path\":\"/second\",\"ok\":true}",
        "keep-alive connection must stay usable; forward stderr:\n{}",
        forward.diagnostics()
    );

    forward.stop();
    let _ = daemon.kill();
}

/// ③ CDP 形态: websocket 握手 + 双向文本帧 + close。
#[test]
fn forward_should_carry_websocket_frames() {
    let server = WebSocketEchoServer::start();
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert!(wait_listening(daemon_port, Duration::from_secs(5)));

    let listen_port = allocate_tcp_port();
    let (mut forward, receipt) =
        spawn_forward(daemon_port, &format!("127.0.0.1:{}", server.port), listen_port, &[]);
    assert!(!forward.forward_id.is_empty(), "receipt: {receipt}");
    assert!(wait_listening(listen_port, Duration::from_secs(5)));

    let mut socket = TcpStream::connect(("127.0.0.1", listen_port)).expect("connect");
    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    socket
        .write_all(
            format!(
                "GET /devtools/browser HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .expect("handshake request");

    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).expect("handshake response");
        head.push(byte[0]);
    }
    let head_text = String::from_utf8_lossy(&head).to_string();
    assert!(
        head_text.starts_with("HTTP/1.1 101"),
        "websocket upgrade must survive the tunnel: {head_text}"
    );
    assert!(
        head_text.contains(&websocket_accept_key(key)),
        "accept key must match: {head_text}"
    );

    write_client_frame(&mut socket, b"{\"id\":1,\"method\":\"Runtime.evaluate\"}");
    let (opcode, payload) = read_client_frame(&mut socket)
        .unwrap_or_else(|| panic!("echo frame; forward stderr:\n{}", forward.diagnostics()));
    assert_eq!(opcode, 0x1);
    assert_eq!(
        String::from_utf8_lossy(&payload),
        "{\"ID\":1,\"METHOD\":\"RUNTIME.EVALUATE\"}"
    );

    write_client_frame(&mut socket, b"second");
    let (_, payload) = read_client_frame(&mut socket).expect("second echo");
    assert_eq!(String::from_utf8_lossy(&payload), "SECOND");

    let _ = socket.write_all(&[0x88, 0x80, 1, 2, 3, 4]);
    let mut close = [0_u8; 2];
    socket.read_exact(&mut close).expect("close frame");
    assert_eq!(close[0] & 0x0F, 0x8, "close frame must come back");

    forward.stop();
    let _ = daemon.kill();
}

fn write_client_frame(socket: &mut TcpStream, payload: &[u8]) {
    let mask = [0x11_u8, 0x22, 0x33, 0x44];
    let masked: Vec<u8> = payload
        .iter()
        .enumerate()
        .map(|(index, byte)| byte ^ mask[index % 4])
        .collect();
    let mut frame = vec![0x81, 0x80 | payload.len() as u8];
    frame.extend_from_slice(&mask);
    frame.extend_from_slice(&masked);
    socket.write_all(&frame).expect("client frame");
}

/// ④ 半关闭: 客户端 `shutdown(SHUT_WR)` 之后仍要收完整个响应。
#[test]
fn forward_should_propagate_half_close() {
    let server = HttpServer::start(b"payload".to_vec());
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert!(wait_listening(daemon_port, Duration::from_secs(5)));

    let listen_port = allocate_tcp_port();
    let (mut forward, _) =
        spawn_forward(daemon_port, &format!("127.0.0.1:{}", server.port), listen_port, &[]);
    assert!(wait_listening(listen_port, Duration::from_secs(5)));

    let mut socket = TcpStream::connect(("127.0.0.1", listen_port)).expect("connect");
    socket
        .write_all(b"GET /half HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .expect("write request");
    socket.shutdown(Shutdown::Write).expect("half close");

    let mut response = Vec::new();
    socket
        .read_to_end(&mut response)
        .expect("read to EOF after half close");
    let text = String::from_utf8_lossy(&response);
    assert!(
        text.starts_with("HTTP/1.1 200 OK"),
        "response head after half close: {text}"
    );
    assert!(
        text.ends_with("{\"path\":\"/half\",\"ok\":true}"),
        "body must be complete after half close: {text}"
    );

    forward.stop();
    let _ = daemon.kill();
}

/// ④b 反向半关闭: 服务端先 FIN, 客户端还在上传 —— 响应不能丢, 上传也不能被提前掐断。
#[test]
fn forward_should_not_tear_down_when_the_remote_half_closes_first() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("server bind");
    let server_port = listener.local_addr().expect("addr").port();
    let received = Arc::new(Mutex::new(0_usize));
    let received_handle = Arc::clone(&received);
    thread::spawn(move || {
        // 循环 accept: `wait_listening` 的探活连接也会被转发进来 (它一进来就关),
        // 那种连接读到 0 字节, 直接跳过。
        for socket in listener.incoming() {
            let Ok(mut socket) = socket else { return };
            let _ = socket.set_nonblocking(false);
            let total = Arc::clone(&received_handle);
            thread::spawn(move || {
                let mut first = [0_u8; 1024];
                let got = socket.read(&mut first).unwrap_or(0);
                if got == 0 {
                    return;
                }
                let _ = socket.write_all(b"EARLY-RESPONSE");
                let _ = socket.shutdown(Shutdown::Write);
                // 继续吃客户端还在上传的字节, 直到它自己 EOF。
                let mut buffer = [0_u8; 4096];
                loop {
                    match socket.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(len) => {
                            if let Ok(mut value) = total.lock() {
                                *value += len;
                            }
                        }
                    }
                }
            });
        }
    });

    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert!(wait_listening(daemon_port, Duration::from_secs(5)));

    let listen_port = allocate_tcp_port();
    let (mut forward, receipt) =
        spawn_forward(daemon_port, &format!("127.0.0.1:{server_port}"), listen_port, &[]);
    assert!(!forward.forward_id.is_empty(), "receipt: {receipt}");
    assert!(wait_listening(listen_port, Duration::from_secs(5)));

    let mut socket = TcpStream::connect(("127.0.0.1", listen_port)).expect("connect");
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");

    // 服务端要读到 1024 字节才回应; 先上传第一段。
    socket
        .write_all(&vec![b'a'; 1024])
        .expect("first upload chunk");

    let mut response = vec![0_u8; 32];
    let read = socket.read(&mut response).expect("early response");
    let text = String::from_utf8_lossy(&response[..read]).to_string();
    assert!(
        text.contains("EARLY-RESPONSE"),
        "response sent before the remote FIN must arrive: {text}"
    );

    // 远端已经半关闭, 但这条流还没结束: 客户端继续上传必须仍被接受。
    let chunk = vec![b'x'; 16 * 1024];
    for _ in 0..4 {
        socket
            .write_all(&chunk)
            .expect("upload must still work after the remote half-closed");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        *received.lock().expect("received lock") >= 1024,
        "the server must have read the client's bytes"
    );

    forward.stop();
    let _ = daemon.kill();
}

/// ⑤ 饱和对照: 慢读者把转发压满时, 另一条连接上的 `@ping` 仍要在预算内回 pong。
#[test]
fn forward_should_not_starve_the_control_plane() {
    let body: Vec<u8> = (0..=255u8).cycle().take(2 << 20).collect();
    let server = HttpServer::start(body);
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert!(wait_listening(daemon_port, Duration::from_secs(5)));

    let listen_port = allocate_tcp_port();
    let (mut forward, _) =
        spawn_forward(daemon_port, &format!("127.0.0.1:{}", server.port), listen_port, &[]);
    assert!(wait_listening(listen_port, Duration::from_secs(5)));

    let slow_stop = Arc::new(AtomicBool::new(false));
    let mut slow_readers = Vec::new();
    for _ in 0..4 {
        let stop = Arc::clone(&slow_stop);
        let port = listen_port;
        slow_readers.push(thread::spawn(move || {
            let Ok(mut socket) = TcpStream::connect(("127.0.0.1", port)) else {
                return;
            };
            let _ = socket.write_all(b"GET /big HTTP/1.1\r\nHost: x\r\n\r\n");
            socket
                .set_read_timeout(Some(Duration::from_millis(100)))
                .ok();
            let mut buffer = [0_u8; 2048];
            while !stop.load(Ordering::SeqCst) {
                match socket.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(_) => thread::sleep(Duration::from_millis(40)),
                    Err(_) => continue,
                }
            }
        }));
    }
    // 给慢读者一点时间把队列压起来。
    thread::sleep(Duration::from_millis(600));

    let mut worst = Duration::ZERO;
    for attempt in 0..3 {
        let started = Instant::now();
        let output = Command::new(rdog_binary_path())
            .args([
                "control",
                "127.0.0.1",
                &daemon_port.to_string(),
                &format!("@ping#{attempt}"),
            ])
            .env("HOME", test_isolated_home())
            .stdin(Stdio::null())
            .output()
            .expect("ping should run");
        let elapsed = started.elapsed();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("\"pong\":true"),
            "ping {attempt} did not answer while forwarding was saturated: {stdout}"
        );
        worst = worst.max(elapsed);
    }
    assert!(
        worst < Duration::from_secs(3),
        "ping under saturation took {worst:?}, budget is 3s"
    );

    slow_stop.store(true, Ordering::SeqCst);
    for handle in slow_readers {
        let _ = handle.join();
    }
    forward.stop();
    let _ = daemon.kill();
}

/// ⑥ 会话断: daemon 被杀后本地监听必须关掉, 客户端进程退出。
#[test]
fn forward_listener_should_close_when_the_control_session_dies() {
    let server = HttpServer::start(b"x".to_vec());
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert!(wait_listening(daemon_port, Duration::from_secs(5)));

    let listen_port = allocate_tcp_port();
    let (mut forward, _) =
        spawn_forward(daemon_port, &format!("127.0.0.1:{}", server.port), listen_port, &[]);
    assert!(wait_listening(listen_port, Duration::from_secs(5)));

    daemon.kill().expect("kill daemon");
    assert!(
        wait_not_listening(listen_port, Duration::from_secs(5)),
        "local listener must close within 5s of the control session ending"
    );
    let status = wait_until(Duration::from_secs(5), || {
        matches!(forward.child.try_wait(), Ok(Some(_)))
    });
    assert!(status, "forward process must exit after losing its session");
    let exit = forward.child.wait().expect("exit status");
    assert!(
        !exit.success(),
        "losing the control session is not a clean shutdown (exit={exit:?})"
    );
    forward.stop();
}

/// ⑦ 策略对照: 非 loopback 目标不带开关 → 拒绝 + 原因码; 带开关但 daemon 不许 → 同样拒绝。
#[test]
fn forward_should_reject_non_loopback_dial_without_explicit_allow() {
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert!(wait_listening(daemon_port, Duration::from_secs(5)));

    let listen_port = allocate_tcp_port();
    let output = Command::new(rdog_binary_path())
        .args([
            "forward",
            &format!("127.0.0.1:{daemon_port}"),
            "10.1.2.3:80",
            "--listen",
            &format!("127.0.0.1:{listen_port}"),
        ])
        .env("HOME", test_isolated_home())
        .stdin(Stdio::null())
        .output()
        .expect("forward should run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("forward_remote_policy_denied"),
        "expected a policy reason code, got: {stderr}"
    );
    assert!(!output.status.success(), "rejected dial must exit non-zero");

    // 带开关, 但 daemon 侧 `[forward].allow_non_loopback_dial` 默认关 → 仍拒。
    let output = Command::new(rdog_binary_path())
        .args([
            "forward",
            &format!("127.0.0.1:{daemon_port}"),
            "10.1.2.3:80",
            "--listen",
            &format!("127.0.0.1:{listen_port}"),
            "--allow-remote-host",
        ])
        .env("HOME", test_isolated_home())
        .stdin(Stdio::null())
        .output()
        .expect("forward should run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    // 两种拒绝成因是两个码: 客户端没允许 vs daemon 策略没开。
    assert!(
        stderr.contains("forward_non_loopback_dial_disabled")
            && stderr.contains("allow_non_loopback_dial"),
        "daemon-side policy must have its own code and name the switch: {stderr}"
    );

    let _ = daemon.kill();
}

/// ⑧ 老 daemon: 不认识 `@forward` 时必须报 unsupported 并退出, 不许挂住。
#[test]
fn forward_should_report_unsupported_for_an_old_daemon() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("stub bind");
    let stub_port = listener.local_addr().expect("addr").port();
    let stub = thread::spawn(move || {
        if let Ok((mut socket, _)) = listener.accept() {
            let mut reader = BufReader::new(socket.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let _ = socket.write_all(
                "@response {\"code\":64,\"error\":\"不支持的控制指令类型: forward\"}\n".as_bytes(),
            );
            thread::sleep(Duration::from_millis(200));
        }
    });
    // 让桩的 port 保持监听: 用一个 Arc 维持 listener 生命周期不现实, 直接同步等待。
    let listen_port = allocate_tcp_port();
    let started = Instant::now();
    let output = Command::new(rdog_binary_path())
        .args([
            "forward",
            &format!("127.0.0.1:{stub_port}"),
            "127.0.0.1:9222",
            "--listen",
            &format!("127.0.0.1:{listen_port}"),
        ])
        .env("HOME", test_isolated_home())
        .stdin(Stdio::null())
        .output()
        .expect("forward should run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unsupported_by_target"),
        "old daemon must be reported as unsupported: {stderr}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(9),
        "unsupported must fail fast, not hang until the ready deadline"
    );
    assert!(!output.status.success());
    let _ = stub.join();
}

/// ⑨ 本地端口占用: 在拨号之前就报, 且不建立会话。
#[test]
fn forward_should_report_local_port_in_use() {
    let holder = TcpListener::bind("127.0.0.1:0").expect("holder bind");
    let listen_port = holder.local_addr().expect("addr").port();
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert!(wait_listening(daemon_port, Duration::from_secs(5)));

    let output = Command::new(rdog_binary_path())
        .args([
            "forward",
            &format!("127.0.0.1:{daemon_port}"),
            "127.0.0.1:9222",
            "--listen",
            &format!("127.0.0.1:{listen_port}"),
        ])
        .env("HOME", test_isolated_home())
        .stdin(Stdio::null())
        .output()
        .expect("forward should run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("local_port_in_use"),
        "occupied listen port must be named: {stderr}"
    );
    let _ = daemon.kill();
}

/// ⑩ `--list` / `--close`: 列表给出 addr/字节/连接数; close 后监听关闭且状态文件清理。
#[test]
fn forward_list_and_close_should_manage_the_session() {
    let server = HttpServer::start(b"x".to_vec());
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert!(wait_listening(daemon_port, Duration::from_secs(5)));

    let listen_port = allocate_tcp_port();
    let (mut forward, _) =
        spawn_forward(daemon_port, &format!("127.0.0.1:{}", server.port), listen_port, &[]);
    assert!(wait_listening(listen_port, Duration::from_secs(5)));

    let mut socket = TcpStream::connect(("127.0.0.1", listen_port)).expect("connect");
    socket
        .write_all(b"GET /x HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("write");
    let _ = read_http_response(&mut socket);

    let listed = Command::new(rdog_binary_path())
        .args(["forward", "--list"])
        .env("HOME", test_isolated_home())
        .output()
        .expect("list should run");
    let listing = String::from_utf8_lossy(&listed.stdout).to_string();
    assert!(
        listing.contains(&forward.forward_id),
        "list must show the live forward: {listing}"
    );
    assert!(
        listing.contains(&format!("127.0.0.1:{listen_port}")),
        "list must show the local address: {listing}"
    );

    let closed = Command::new(rdog_binary_path())
        .args(["forward", "--close", &forward.forward_id])
        .env("HOME", test_isolated_home())
        .output()
        .expect("close should run");
    assert!(
        closed.status.success(),
        "close should succeed: {}",
        String::from_utf8_lossy(&closed.stderr)
    );
    assert!(
        wait_not_listening(listen_port, Duration::from_secs(5)),
        "close must free the local listener"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            matches!(forward.child.try_wait(), Ok(Some(_)))
        }),
        "closed forward process must exit"
    );
    forward.stop();

    // 只看自己这条: 同一进程里并行的其它用例各有自己的快照文件。
    let state_path = test_isolated_home()
        .join(".rdog/forward")
        .join(format!("{}.json", forward.forward_id));
    assert!(
        !state_path.exists(),
        "state snapshot must be removed on close: {}",
        state_path.display()
    );
    let _ = daemon.kill();
}

// ---------------------------------------------------------------------------
// Zenoh 链路 (rag 里 `rdog forward lab ...` 的主路径)
// ---------------------------------------------------------------------------

/// 起一个真 Zenoh router daemon (隔离 HOME, 与客户端共用同一份凭证)。
fn spawn_zenoh_router_daemon() -> (Child, u16, String) {
    let port = allocate_tcp_port();
    let namespace = "lab";
    let daemon_name = "fwdrouter";
    let config = format!(
        r#"[observation]
durable_enabled = false

[zenoh]
enabled = true
mode = "router"
namespace = "{namespace}"
daemon_name = "{daemon_name}"
listen_endpoints = ["tcp/127.0.0.1:{port}"]
request_timeout_ms = 3000
startup_guard_window_ms = 1000
"#
    );
    let config_path = test_isolated_home().join("zenoh_forward_router.toml");
    std::fs::write(&config_path, config).expect("router config should write");

    let child = Command::new(rdog_binary_path())
        .args(["daemon", "-c", config_path.to_str().expect("utf8 path")])
        .env("HOME", test_isolated_home())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("zenoh router daemon should start");
    (child, port, daemon_name.to_owned())
}

#[test]
fn forward_should_carry_http_over_zenoh_session_bridge() {
    let server = HttpServer::start(b"zenoh-payload".to_vec());
    let (mut daemon, router_port, daemon_name) = spawn_zenoh_router_daemon();
    // daemon 的日志走 stderr; ready marker 只有在这里能看见。
    let daemon_stdout = daemon.stdout.take().expect("stdout");
    let daemon_stderr = daemon.stderr.take().expect("stderr");
    let ready = Arc::new(AtomicBool::new(false));
    let collected = Arc::new(Mutex::new(String::new()));
    {
        let ready = Arc::clone(&ready);
        let collected = Arc::clone(&collected);
        thread::spawn(move || {
            let reader = BufReader::new(daemon_stderr);
            for line in reader.lines().map_while(Result::ok) {
                if line.contains("zenoh router daemon ready") {
                    ready.store(true, Ordering::SeqCst);
                }
                if let Ok(mut text) = collected.lock() {
                    text.push_str(&line);
                    text.push('\n');
                }
            }
        });
    }
    thread::spawn(move || {
        let mut sink = String::new();
        let _ = BufReader::new(daemon_stdout).read_to_string(&mut sink);
    });
    assert!(
        wait_until(Duration::from_secs(25), || ready.load(Ordering::SeqCst)),
        "zenoh router daemon never became ready; output:\n{}",
        collected
            .lock()
            .map(|text| text.clone())
            .unwrap_or_default()
    );

    let listen_port = allocate_tcp_port();
    let mut child = Command::new(rdog_binary_path())
        .args([
            "forward",
            "--transport",
            "zenoh",
            "--namespace",
            "lab",
            "--entry-point",
            &format!("tcp/127.0.0.1:{router_port}"),
            &daemon_name,
            &format!("127.0.0.1:{}", server.port),
            "--listen",
            &format!("127.0.0.1:{listen_port}"),
        ])
        .env("HOME", test_isolated_home())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("zenoh forward should start");

    assert!(
        wait_listening(listen_port, Duration::from_secs(30)),
        "zenoh forward listener never came up"
    );

    let mut socket = TcpStream::connect(("127.0.0.1", listen_port)).expect("connect");
    socket
        .write_all(b"GET /zenoh HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("write request");
    let (head, payload) = read_http_response(&mut socket);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "status: {head}");
    assert_eq!(
        String::from_utf8_lossy(&payload),
        "{\"path\":\"/zenoh\",\"ok\":true}"
    );

    let _ = child.kill();
    let _ = child.wait();
    let _ = daemon.kill();
    let _ = daemon.wait();
}
