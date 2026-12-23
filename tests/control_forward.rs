#![cfg(unix)]

//! 端口转发端到端 (specs/rdog-port-forward-plan.md §验证矩阵)。
//!
//! 全部走真实二进制 + 真实 socket: 一个真 HTTP 服务、一个 CDP 形态的 websocket 回显
//! 服务, 经 `rdog forward` 访问。判据是**字节与原文一致 / 双向帧真的通**, 不是「帧能解析」。

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{IpAddr, Shutdown, TcpListener, TcpStream, UdpSocket},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[path = "support/child_guard.rs"]
mod child_guard;

use child_guard::ChildGuard;

#[path = "support/test_ports.rs"]
mod test_ports;

use test_ports::allocate_tcp_port;

/// 同时**真起进程**的用例数上限。
///
/// 这套用例每个都 spawn 一个真 daemon + 一个真 forward 客户端。默认并行 (`--test-threads`
/// = CPU 数) 时会有十几个 daemon 同时启动, 小机器上就是资源争抢 —— 表现成「预算内监听没起来」
/// 这类夹具失败 (`main` `5fc127c` 上 30 轮 1 红, RAI-1530)。这里只**限并发**, 不加锁也没有
/// 共享状态要串行化 (与 `parallel-test-global-state-single-lock` 不是同一件事)。
///
/// 为什么是 4: 本机 (16 核) 上 `--test-threads` 1/2/4/8/16 各跑 20 轮**没有一次失败**, 单轮耗时
/// 5.0s / 2.75s / 1.91s / 1.49s / 1.41s —— 读数定不出「失败阈值」, 只能定「代价」: 4 并发比
/// 不限并发多 0.5s, 却把 spawned 进程数从「2 × CPU 数」压到 8 个。所以这是**保守上限**而不是
/// 实测阈值; 真正验证它是否治住 flake, 只能在出事的那台机器上看。
const MAX_CONCURRENT_PROCESS_TESTS: usize = 4;

/// 占一个真进程名额, drop 时归还。
struct ProcessSlot(());

impl Drop for ProcessSlot {
    fn drop(&mut self) {
        let (lock, condvar) = slot_gate();
        let mut active = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *active -= 1;
        condvar.notify_one();
    }
}

fn slot_gate() -> &'static (Mutex<usize>, Condvar) {
    static GATE: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    GATE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

/// 取一个真进程名额; 名额满时阻塞等待 (不是失败)。
fn process_slot() -> ProcessSlot {
    let (lock, condvar) = slot_gate();
    let mut active = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    while *active >= MAX_CONCURRENT_PROCESS_TESTS {
        active = condvar
            .wait(active)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    *active += 1;
    ProcessSlot(())
}

/// daemon / forward 客户端**首次就绪**的等待上限。
///
/// 冷启首轮要把刚落盘的二进制映射起来再起 daemon (CI 上还叠着动态库与临时目录),
/// 5s 有过一次实测踩线: `main` `8b20c35` 首轮 `forward_should_dial_remote_host_under_daemon_any_policy`
/// 失败, 之后 55 轮暖机全绿 (RAI-1530)。这是**夹具预算**, 不是产品时延指标 ——
/// 产品侧的行为预算 (例如「会话断后监听 5s 内关闭」) 仍按 5s 断言, 不在这里放宽。
const STARTUP_BUDGET: Duration = Duration::from_secs(15);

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
    spawn_control_daemon_with_env(port, &[])
}

/// 同一份 daemon 启动夹具, 额外注入 `[forward]` 策略环境变量。
fn spawn_control_daemon_with_env(port: u16, extra: &[(&str, &str)]) -> Child {
    let mut command = Command::new(rdog_binary_path());
    command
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
        .env("RDOG_INBOUND__MODE", "control");
    for (key, value) in extra {
        command.env(key, value);
    }
    if !extra.is_empty() {
        // 策略类环境变量要和 cwd 里的平台模板隔离: 模板里显式写了 dial_policy,
        // 再叠加一个相反的环境变量就成了「两个键互相矛盾」——那是生产里正确、
        // 这里是夹具噪音。
        command.current_dir(test_isolated_home());
    }
    // daemon 的 stderr 落到文件: 就绪等待失败时要把它带进 panic —— `8b20c35` / `9633540`
    // 两次冷启失败只留下用例名, 就是因为这里把 stderr 丢进了 /dev/null (RAI-1530)。
    let stderr = if std::env::var_os("RDOG_TEST_DAEMON_STDERR").is_some() {
        Stdio::inherit()
    } else {
        Stdio::from(std::fs::File::create(daemon_stderr_path(port)).expect("daemon stderr file"))
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("daemon should start")
}

fn daemon_stderr_path(port: u16) -> PathBuf {
    test_isolated_home().join(format!("daemon-{port}.stderr"))
}

fn daemon_stderr_tail(port: u16) -> String {
    let Ok(text) = std::fs::read_to_string(daemon_stderr_path(port)) else {
        return "<没有 stderr: 进程没起来就已经失败>".to_owned();
    };
    let tail: String = text
        .chars()
        .rev()
        .take(2_000)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if tail.trim().is_empty() {
        "<daemon stderr 为空>".to_owned()
    } else {
        tail
    }
}

/// 本机的一个非 loopback IPv4。
///
/// 用它当「被控端所在网段里的另一台机器」: 服务真的绑在非回环地址上, daemon 真的
/// 走内核网络栈拨过去 —— 不是回环替身, 也不碰任何外部主机 (UDP `connect` 不发包,
/// 只用来问内核「出这个地址的源 IP 是谁」)。
fn non_loopback_ipv4() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("10.255.255.255:9").ok()?;
    let addr = socket.local_addr().ok()?.ip();
    if addr.is_loopback() || addr.is_unspecified() {
        return None;
    }
    Some(addr)
}

fn require_non_loopback_ipv4() -> IpAddr {
    match non_loopback_ipv4() {
        Some(addr) => addr,
        None => panic!(
            "这台机器只有 loopback, 没法验非 loopback 拨号; 这条用例必须在有机外地址的机器上跑"
        ),
    }
}

fn read_http_body(port: u16, path: &str) -> String {
    let mut socket = TcpStream::connect(("127.0.0.1", port)).expect("connect local forward");
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    write!(
        socket,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .expect("write request");
    let (head, body) = read_http_response(&mut socket);
    assert!(head.starts_with("HTTP/1.1 200"), "unexpected head: {head}");
    String::from_utf8_lossy(&body).into_owned()
}

fn run_forward_expecting_exit(daemon_port: u16, remote: &str, flags: &[&str]) -> String {
    // 这里是「拒绝原因必须对」的用例: 端口要是被别处占着, 客户端会先报
    // `local_port_in_use` 把真正要断言的错误码盖掉。
    let listen_port = allocate_quiet_listen_port();
    let mut args = vec![
        "forward".to_owned(),
        format!("127.0.0.1:{daemon_port}"),
        remote.to_owned(),
        "--listen".to_owned(),
        format!("127.0.0.1:{listen_port}"),
    ];
    args.extend(flags.iter().map(|flag| (*flag).to_owned()));
    let output = Command::new(rdog_binary_path())
        .args(&args)
        .env("HOME", test_isolated_home())
        .stdin(Stdio::null())
        .output()
        .expect("forward should run");
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn probe_connect(port: u16) -> std::io::Result<()> {
    TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse().expect("addr"),
        Duration::from_millis(200),
    )
    .map(|_| ())
}

fn is_listening(port: u16) -> bool {
    probe_connect(port).is_ok()
}

/// 反向对照要的本地端口: 「转发还没建立时, 这个号上没人应答」。
///
/// 这条**不能**写成「这个端口此刻空闲」。`allocate_tcp_port` 的 bind 探针拿到号就 drop 了
/// socket, 号已经回到内核可分配池 —— 从那一刻到断言之间, 任何进程都可能占它, 断言空闲
/// 等于赌时序 (`main` `a9b7f95` 上 `forward_should_carry_http_both_ways` 的偶发红就是这个,
/// RAI-1530)。也没法「整个用例期间自己持有它」: 这个号稍后要由 forward 客户端 bind。
///
/// 所以只断言能观测到的那件事: 探测「没人应答」; 万一有人应答 (说明这个号被别人占了),
/// 换号重试 —— 有界, 且不把别人的占用算成本用例的失败。探测结果写进 panic 消息。
fn allocate_quiet_listen_port() -> u16 {
    const ATTEMPTS: usize = 5;
    let mut tried = Vec::with_capacity(ATTEMPTS);
    for attempt in 1..=ATTEMPTS {
        let port = allocate_tcp_port();
        match probe_connect(port) {
            // 没人应答 = 反向对照成立, 就用这个号。
            Err(err) if !matches!(err.kind(), std::io::ErrorKind::Interrupted) => return port,
            Ok(()) => tried.push(format!(
                "attempt {attempt}: 127.0.0.1:{port} 已有服务应答 (connect ok)"
            )),
            Err(err) => tried.push(format!(
                "attempt {attempt}: 127.0.0.1:{port} 探测被中断: {err}"
            )),
        }
    }
    panic!(
        "连续 {ATTEMPTS} 次分配到的端口在转发建立前就不安静:\n{}",
        tried.join("\n")
    );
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

/// 等 daemon 就绪; 失败时把它的 stderr 尾巴带进 panic。
///
/// 就绪预算是 `STARTUP_BUDGET` (15s): 冷启首轮要加载刚落盘的二进制, 5s 有过实测踩线。
/// 失败信息必须自带原因 —— 空断言让 RAI-1530 的两次失败只留下了用例名。
fn assert_daemon_ready(port: u16) {
    if wait_listening(port, STARTUP_BUDGET) {
        return;
    }
    panic!(
        "daemon never listened on 127.0.0.1:{port} within {STARTUP_BUDGET:?}\ndaemon stderr tail:\n{}",
        daemon_stderr_tail(port)
    );
}

/// 等 forward 客户端把本地监听立起来; 失败时带上客户端自己的 stderr 抄本。
fn assert_forward_listening(forward: &ForwardProcess, port: u16) {
    if wait_listening(port, STARTUP_BUDGET) {
        return;
    }
    panic!(
        "forward listener 127.0.0.1:{port} never came up within {STARTUP_BUDGET:?}\nclient stderr:\n{}",
        forward.diagnostics()
    );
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
        Self::start_on("127.0.0.1:0", body)
    }

    /// 绑到指定地址 (非 loopback 场景: 服务必须真的不在回环上, 否则测不到策略)。
    fn start_on(bind: &str, body: Vec<u8>) -> Self {
        let listener = TcpListener::bind(bind).expect("http server should bind");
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
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .to_owned();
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
                format!(
                    "server body write failed after {} bytes: {err}",
                    payload.len()
                ),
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
    child: ChildGuard,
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
                }
                // 人读回执是 3 行 (id / 警告 / dial_policy), 建立成功要连放行依据一起拿到。
                if !forward_id.is_empty() && receipt.contains("dial_policy=") {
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
        child: ChildGuard::new(child),
        forward_id: forward_id.clone(),
        diagnostics,
    };
    (process, receipt)
}

/// `allocate_quiet_listen_port` + `spawn_forward`; 真撞上 `local_port_in_use` 就换号重试。
///
/// 分配器只保证「探针那一刻没人应答」。从探针到 forward 子进程真正 bind 之间还有一个进程启动
/// 窗口 (子进程要起进程、读配置才 bind), 别人可能在这里占走这个号 —— 那会以
/// `local_port_in_use` 出现在客户端 stderr 里 (RAI-1530 评审)。这是环境噪音, 不是被测行为:
/// 换号重来, 不把一次占用算成红; 三次都被占才把最后一个结果交回去让用例报。
fn spawn_forward_on_a_quiet_port(
    target_port: u16,
    remote: &str,
    extra_args: &[&str],
) -> (ForwardProcess, String, u16) {
    const ATTEMPTS: usize = 3;
    for attempt in 1..=ATTEMPTS {
        // 反向对照 (「转发建立之前这个号上没人应答」) 就在这一步完成。
        let listen_port = allocate_quiet_listen_port();
        let (mut forward, receipt) = spawn_forward(target_port, remote, listen_port, extra_args);
        if !forward.forward_id.is_empty() {
            return (forward, receipt, listen_port);
        }
        let exited = wait_until(Duration::from_secs(2), || {
            matches!(forward.child.try_wait(), Ok(Some(_)))
        });
        let diagnostics = forward.diagnostics();
        let stolen = diagnostics.contains("local_port_in_use");
        if !stolen || attempt == ATTEMPTS {
            return (forward, receipt, listen_port);
        }
        if !exited {
            forward.stop();
        }
        eprintln!(
            "attempt {attempt}: 127.0.0.1:{listen_port} 在子进程 bind 前被别处抢走 (local_port_in_use), 换号重试"
        );
    }
    unreachable!("ATTEMPTS >= 1 且最后一次直接返回")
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
                push_trace(
                    &http_trace(),
                    format!("app read EOF after {} bytes", buffer.len()),
                );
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
                push_trace(
                    &http_trace(),
                    format!("app read error after {} bytes: {err}", buffer.len()),
                );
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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let body: Vec<u8> = (0..=255u8).cycle().take(1 << 20).collect();
    let server = HttpServer::start(body.clone());
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert_daemon_ready(daemon_port);

    // ② 反向对照: 转发还没建立时, 这个号上没人应答 —— 判定在 `spawn_forward_on_a_quiet_port`
    // 的探测里完成 (有人应答就换号; 子进程 bind 前被抢走则换号重来), 不另加一次空闲断言。
    let (mut forward, receipt, listen_port) =
        spawn_forward_on_a_quiet_port(daemon_port, &format!("127.0.0.1:{}", server.port), &[]);
    assert!(
        !forward.forward_id.is_empty(),
        "forward receipt should carry a forward_id: {receipt}"
    );
    assert_forward_listening(&forward, listen_port);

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
        http_trace()
            .lock()
            .map(|text| text.clone())
            .unwrap_or_default()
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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let server = WebSocketEchoServer::start();
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert_daemon_ready(daemon_port);

    let (mut forward, receipt, listen_port) =
        spawn_forward_on_a_quiet_port(daemon_port, &format!("127.0.0.1:{}", server.port), &[]);
    assert!(!forward.forward_id.is_empty(), "receipt: {receipt}");
    assert_forward_listening(&forward, listen_port);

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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let server = HttpServer::start(b"payload".to_vec());
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert_daemon_ready(daemon_port);

    let (mut forward, _, listen_port) =
        spawn_forward_on_a_quiet_port(daemon_port, &format!("127.0.0.1:{}", server.port), &[]);
    assert_forward_listening(&forward, listen_port);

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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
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
    assert_daemon_ready(daemon_port);

    let (mut forward, receipt, listen_port) =
        spawn_forward_on_a_quiet_port(daemon_port, &format!("127.0.0.1:{server_port}"), &[]);
    assert!(!forward.forward_id.is_empty(), "receipt: {receipt}");
    assert_forward_listening(&forward, listen_port);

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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let body: Vec<u8> = (0..=255u8).cycle().take(2 << 20).collect();
    let server = HttpServer::start(body);
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert_daemon_ready(daemon_port);

    let (mut forward, _, listen_port) =
        spawn_forward_on_a_quiet_port(daemon_port, &format!("127.0.0.1:{}", server.port), &[]);
    assert_forward_listening(&forward, listen_port);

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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let server = HttpServer::start(b"x".to_vec());
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert_daemon_ready(daemon_port);

    let (mut forward, _, listen_port) =
        spawn_forward_on_a_quiet_port(daemon_port, &format!("127.0.0.1:{}", server.port), &[]);
    assert_forward_listening(&forward, listen_port);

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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert_daemon_ready(daemon_port);

    let listen_port = allocate_quiet_listen_port();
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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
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
    let listen_port = allocate_quiet_listen_port();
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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let holder = TcpListener::bind("127.0.0.1:0").expect("holder bind");
    let listen_port = holder.local_addr().expect("addr").port();
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert_daemon_ready(daemon_port);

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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let server = HttpServer::start(b"x".to_vec());
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert_daemon_ready(daemon_port);

    let (mut forward, _, listen_port) =
        spawn_forward_on_a_quiet_port(daemon_port, &format!("127.0.0.1:{}", server.port), &[]);
    assert_forward_listening(&forward, listen_port);

    let mut socket = TcpStream::connect(("127.0.0.1", listen_port)).expect("connect");
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let request = b"GET /x HTTP/1.1\r\nHost: x\r\n\r\n";
    socket.write_all(request).expect("write");
    let (head, body) = read_http_response(&mut socket);
    assert_eq!(body, br#"{"path":"/x","ok":true}"#);
    let expected = (request.len() as u64, (head.len() + body.len()) as u64);
    assert_ne!(expected.0, expected.1);
    let mut actual = None;
    assert!(
        wait_until(Duration::from_secs(3), || {
            actual = forward_snapshots()
                .into_iter()
                .find(|item| item["id"] == forward.forward_id)
                .and_then(|item| Some((item["bytes_up"].as_u64()?, item["bytes_down"].as_u64()?)));
            actual == Some(expected)
        }),
        "list wire bytes (up, down): expected {expected:?}, got {actual:?}"
    );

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

fn forward_snapshots() -> Vec<serde_json::Value> {
    let output = Command::new(rdog_binary_path())
        .args(["forward", "--list", "--json"])
        .env("HOME", test_isolated_home())
        .output()
        .expect("list forward snapshots");
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("forward list JSON")
        ["forwards"]
        .as_array()
        .expect("forward list array")
        .to_owned()
}

fn group_command(home: &std::path::Path, args: &[&str]) -> Command {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(rdog_binary_path());
    command
        .arg("forward")
        .args(args)
        .env("HOME", home)
        .process_group(0)
        .stdin(Stdio::null());
    command
}

fn group_list(home: &std::path::Path) -> Vec<serde_json::Value> {
    let output = group_command(home, &["--list", "--json"])
        .output()
        .expect("list group");
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("list JSON")["forwards"]
        .as_array()
        .expect("list forwards")
        .to_owned()
}

#[test]
fn forward_group_should_hide_an_uncommitted_member_from_list_and_close() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".rdog/forward");
    std::fs::create_dir_all(&dir).unwrap();
    let member = uuid::Uuid::new_v4().to_string();
    let group = uuid::Uuid::new_v4().to_string();
    std::fs::write(
        dir.join(format!("{member}.json")),
        serde_json::json!({
            "id": member, "group_id": group, "pid": std::process::id(),
            "sampled_at_unix_ms": unix_ms(),
        })
        .to_string(),
    )
    .unwrap();
    assert!(group_list(home.path()).is_empty());
    for id in [&member, &group] {
        let output = group_command(home.path(), &["--close", id, "--json"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(!dir.join(format!("{id}.stop")).exists());
    }
}

fn assert_group_clean(home: &std::path::Path) {
    let dir = home.join(".rdog/forward");
    if dir.exists() {
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "{dir:?}");
    }
    assert!(group_list(home).is_empty());
}

fn group_ports() -> [u16; 2] {
    let reserved = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
    reserved.map(|socket| socket.local_addr().unwrap().port())
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[test]
fn forward_group_should_route_two_services_and_stop_together() {
    let _slot = process_slot();
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert_daemon_ready(daemon_port);
    let first = HttpServer::start(b"chrome-discovery".to_vec());
    let second = HttpServer::start(b"application-api".to_vec());
    let target = format!("127.0.0.1:{daemon_port}");

    for ending in [
        "member-close",
        "group-close",
        "SIGINT",
        "TTL",
        "control-lost",
    ] {
        let home = tempfile::tempdir().unwrap();
        let diagnostics = home.path().join("stderr");
        let (ports, mut child, reader, line_rx, receipt) = (0..5)
            .find_map(|_| {
                let ports = group_ports();
                let first_map = format!("{}=127.0.0.1:{}", ports[0], first.port);
                let second_map = format!("{}={}", ports[1], second.port);
                let mut child = group_command(
                    home.path(),
                    &[
                        &target,
                        "--map",
                        &first_map,
                        "--map",
                        &second_map,
                        "--ttl",
                        "10s",
                        "--json",
                    ],
                )
                .stdout(Stdio::piped())
                .stderr(std::fs::File::create(&diagnostics).unwrap())
                .spawn()
                .map(ChildGuard::new)
                .unwrap();
                let stdout = child.stdout.take().unwrap();
                let (line_tx, line_rx) = std::sync::mpsc::channel();
                let reader = thread::spawn(move || {
                    for line in BufReader::new(stdout).lines() {
                        if line_tx.send(line.unwrap()).is_err() {
                            break;
                        }
                    }
                });
                match line_rx.recv_timeout(STARTUP_BUDGET) {
                    Ok(receipt) => Some((ports, child, reader, line_rx, receipt)),
                    Err(err) => {
                        let error = std::fs::read_to_string(&diagnostics).unwrap();
                        assert!(
                            err == std::sync::mpsc::RecvTimeoutError::Disconnected
                                && error.contains("local_port_in_use"),
                            "group receipt: {err}: {error}"
                        );
                        reader.join().unwrap();
                        None
                    }
                }
            })
            .expect("start group with unoccupied ports");
        let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
        assert_eq!(receipt["ok"], true, "{receipt}");
        let group_id = receipt["group_id"].as_str().expect("group id");
        let members = receipt["forwards"].as_array().expect("group members");
        assert_eq!(members.len(), 2, "{receipt}");
        assert_eq!(members[0]["listen"], format!("127.0.0.1:{}", ports[0]));
        assert_eq!(members[1]["listen"], format!("127.0.0.1:{}", ports[1]));
        assert_eq!(read_http_body(ports[0], "/big"), "chrome-discovery");
        assert_eq!(read_http_body(ports[1], "/big"), "application-api");
        let connections = ports.map(|port| {
            let connection = TcpStream::connect(("127.0.0.1", port)).unwrap();
            connection
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            connection
        });
        let snapshots = group_list(home.path());
        assert_eq!(snapshots.len(), 2, "{snapshots:?}");
        for member in members {
            assert!(snapshots
                .iter()
                .any(|row| { row["id"] == member["forward_id"] && row["group_id"] == group_id }));
        }

        match ending {
            "member-close" | "group-close" => {
                let id = if ending == "member-close" {
                    members[1]["forward_id"].as_str().unwrap()
                } else {
                    group_id
                };
                let output = group_command(home.path(), &["--close", id, "--json"])
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                let close: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(close["group_id"], group_id);
                assert_eq!(close["closed"], id);
            }
            "SIGINT" => assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0),
            "TTL" => {}
            "control-lost" => {
                daemon.kill().unwrap();
                daemon.wait().unwrap();
            }
            _ => unreachable!(),
        }
        let budget = if ending == "TTL" {
            STARTUP_BUDGET
        } else {
            Duration::from_secs(5)
        };
        let mut status = None;
        assert!(
            wait_until(budget, || {
                status = child.try_wait().unwrap();
                status.is_some()
            }),
            "{ending}: group did not exit"
        );
        assert_eq!(
            status.unwrap().success(),
            ending != "control-lost",
            "{ending}"
        );
        reader.join().unwrap();
        assert!(
            line_rx.try_recv().is_err(),
            "{ending}: extra ready receipts"
        );
        for mut connection in connections {
            match connection.read(&mut [0]) {
                Ok(0) => {}
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
                result => panic!("{ending}: group connection not closed: {result:?}"),
            }
        }
        assert_group_clean(home.path());
    }
}

#[test]
fn forward_group_should_reject_all_if_any_mapping_fails() {
    let _slot = process_slot();
    let home = tempfile::tempdir().unwrap();
    let daemon_port = allocate_tcp_port();
    let _daemon = ChildGuard::new(spawn_control_daemon_with_env(
        daemon_port,
        &[("RDOG_FORWARD__MAX_SESSIONS", "2")],
    ));
    assert_daemon_ready(daemon_port);
    let target = format!("127.0.0.1:{daemon_port}");
    let [first_port, second_port] = group_ports();
    let first = format!("{first_port}=9222");
    let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
    let conflict = format!("{}=3000", occupied.local_addr().unwrap().port());
    let invalid = format!("{second_port}=127.0.0.1:0");
    let exposed = format!("0.0.0.0:{second_port}=3000");
    let excessive: Vec<String> = (1..=9).map(|port| format!("{port}=9222")).collect();
    let rejection = |mappings: &[&str]| {
        let mut command = group_command(home.path(), &[&target, "--json"]);
        for mapping in mappings {
            command.args(["--map", mapping]);
        }
        let output = command.output().unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_group_clean(home.path());
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let assert_rejected = |mappings: &[&str], code: &str| {
        let error = rejection(mappings);
        assert!(error.contains(code), "wanted {code}: {error}");
    };
    assert_rejected(&[&first, &first], "duplicate local port");
    assert_rejected(&[&first, &invalid], "invalid mapping");
    assert_rejected(&[&first, &exposed], "invalid mapping");
    assert_rejected(
        &excessive.iter().map(String::as_str).collect::<Vec<_>>(),
        "at most 8",
    );
    for _ in 0..3 {
        assert_rejected(&[&first, &conflict], "local_port_in_use");
        let error = (0..5)
            .map(|_| {
                let [a, b] = group_ports();
                rejection(&[&format!("{a}=9222"), &format!("{b}=192.0.2.1:9222")])
            })
            .find(|error| !error.contains("local_port_in_use"))
            .expect("start policy test with two unoccupied ports");
        assert!(error.contains("forward_remote_policy_denied"), "{error}");
    }
}

#[test]
fn forward_group_should_wait_for_every_member_and_stop_on_one_control_loss() {
    let _slot = process_slot();
    exercise_group_startup(GroupStartup::Late);
}

#[test]
fn forward_group_should_rollback_if_first_member_expires_during_startup() {
    let _slot = process_slot();
    exercise_group_startup(GroupStartup::Expiring);
}

#[test]
fn forward_group_should_reject_missing_daemon_instance_proof() {
    let _slot = process_slot();
    exercise_group_startup(GroupStartup::MissingProof);
}

#[test]
fn forward_group_should_suggest_upgrade_if_daemon_closes_before_ready() {
    let _slot = process_slot();
    exercise_group_startup(GroupStartup::EarlyEof);
}

#[test]
fn forward_group_should_reject_mixed_daemon_instances() {
    let _slot = process_slot();
    exercise_group_startup(GroupStartup::MixedProof);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupStartup {
    Late,
    Expiring,
    EarlyEof,
    MissingProof,
    MixedProof,
}

fn exercise_group_startup(mode: GroupStartup) {
    let home = tempfile::tempdir().unwrap();
    let daemon = TcpListener::bind("127.0.0.1:0").unwrap();
    daemon.set_nonblocking(true).unwrap();
    let target = daemon.local_addr().unwrap().to_string();
    let receipt_path = home.path().join("receipt");
    let diagnostics = home.path().join("stderr");
    let (mut child, first) = (0..5)
        .find_map(|_| {
            let ports = group_ports();
            let mut child = group_command(
                home.path(),
                &[
                    &target,
                    "--map",
                    &format!("{}=9222", ports[0]),
                    "--map",
                    &format!("{}=3000", ports[1]),
                    "--json",
                ],
            )
            .stdout(std::fs::File::create(&receipt_path).unwrap())
            .stderr(std::fs::File::create(&diagnostics).unwrap())
            .spawn()
            .map(ChildGuard::new)
            .unwrap();
            let mut socket = None;
            assert!(wait_until(STARTUP_BUDGET, || {
                socket = daemon.accept().ok().map(|(socket, _)| socket);
                socket.is_some() || child.try_wait().unwrap().is_some()
            }));
            if let Some(socket) = socket {
                return Some((child, socket));
            }
            let error = std::fs::read_to_string(&diagnostics).unwrap();
            assert!(error.contains("local_port_in_use"), "{error}");
            None
        })
        .expect("start group with unoccupied ports");
    let read_socket = |socket: TcpStream| {
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        BufReader::new(socket)
    };
    let mut first = read_socket(first);
    let mut second = None;
    assert!(wait_until(STARTUP_BUDGET, || {
        second = daemon.accept().ok().map(|(socket, _)| socket);
        second.is_some()
    }));
    let mut second = read_socket(second.unwrap());
    let instance = uuid::Uuid::new_v4().to_string();
    let other_instance = uuid::Uuid::new_v4().to_string();
    let allow = |socket: &mut BufReader<TcpStream>, id: &str, ttl_ms: u64| {
        let mut line = String::new();
        socket.read_line(&mut line).unwrap();
        let request: serde_json::Value =
            serde_json::from_str(line.strip_prefix("@forward:").unwrap()).unwrap();
        assert_eq!(request["require_daemon_instance"], true, "{request}");
        let mut ready = serde_json::json!({
            "forward_id": id, "listen": request["listen"], "remote": request["remote"],
            "ttl_ms": ttl_ms, "dial_policy": "loopback_only", "exposed": false,
            "expires_at": "2026-12-22T00:00:00Z",
        });
        let missing = mode == GroupStartup::MissingProof && id == "second";
        if !missing {
            let proof = if mode == GroupStartup::MixedProof && id == "second" {
                &other_instance
            } else {
                &instance
            };
            ready["daemon_instance_id"] = serde_json::json!(proof);
        }
        writeln!(socket.get_mut(), "@forward-ready {ready}").unwrap();
        line.clear();
        if missing {
            assert_eq!(socket.read_line(&mut line).unwrap(), 0, "{line}");
            return request;
        }
        socket.read_line(&mut line).unwrap();
        assert!(line.starts_with("@forward-credit "), "{line}");
        writeln!(
            socket.get_mut(),
            r#"@forward-credit {{"forward_id":"{id}","chunks":1}}"#
        )
        .unwrap();
        line.clear();
        socket.read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), r#"@forward-credit {"ready":true}"#);
        request
    };

    let first_request = allow(
        &mut first,
        "first",
        if mode == GroupStartup::Expiring {
            500
        } else {
            1_800_000
        },
    );
    assert!(group_list(home.path()).is_empty());
    assert!(std::fs::read(&receipt_path).unwrap().is_empty());
    let _application = if mode == GroupStartup::MixedProof {
        let mut connection = TcpStream::connect(first_request["listen"].as_str().unwrap()).unwrap();
        connection
            .write_all(b"must not reach either daemon")
            .unwrap();
        Some(connection)
    } else {
        None
    };
    let advancing = if mode == GroupStartup::Expiring {
        &mut first
    } else if mode == GroupStartup::EarlyEof {
        let mut line = String::new();
        second.read_line(&mut line).unwrap();
        assert!(line.starts_with("@forward:"), "{line}");
        second.get_mut().shutdown(Shutdown::Both).unwrap();
        &mut first
    } else {
        if mode == GroupStartup::Late {
            thread::sleep(Duration::from_millis(5_100));
        }
        let released = unix_ms();
        allow(&mut second, "second", 1_800_000);
        if mode == GroupStartup::Late {
            assert!(wait_until(STARTUP_BUDGET, || {
                std::fs::metadata(&receipt_path).unwrap().len() > 0
            }));
            let rows = group_list(home.path());
            assert_eq!(rows.len(), 2);
            let sample = rows[0]["sampled_at_unix_ms"].as_u64().unwrap();
            assert!(sample >= released, "{rows:?}");
            assert_eq!(rows[1]["sampled_at_unix_ms"], sample);
            first.get_mut().shutdown(Shutdown::Both).unwrap();
        }
        if matches!(mode, GroupStartup::MixedProof | GroupStartup::MissingProof) {
            &mut first
        } else {
            &mut second
        }
    };
    let mut close = String::new();
    advancing.read_line(&mut close).unwrap();
    assert!(close.starts_with("@forward-close:"), "{close}");
    if mode == GroupStartup::MixedProof {
        close.clear();
        second.read_line(&mut close).unwrap();
        assert!(close.starts_with("@forward-close:"), "{close}");
    }
    let mut status = None;
    assert!(wait_until(Duration::from_secs(5), || {
        status = child.try_wait().unwrap();
        status.is_some()
    }));
    assert!(!status.unwrap().success());
    if mode != GroupStartup::Late {
        assert!(std::fs::read(&receipt_path).unwrap().is_empty());
    }
    if mode == GroupStartup::EarlyEof {
        let error = std::fs::read_to_string(&diagnostics).unwrap();
        assert!(
            error.contains("forward_open_aborted")
                && error.contains("upgrade")
                && error.contains("--map"),
            "{error}"
        );
    }
    if matches!(mode, GroupStartup::MixedProof | GroupStartup::MissingProof) {
        let error = std::fs::read_to_string(&diagnostics).unwrap();
        assert!(
            error.contains("upgrade") && error.contains("daemon_instance_id"),
            "{error}"
        );
        if mode == GroupStartup::MixedProof {
            assert!(error.contains("mismatched"), "{error}");
        }
    }
    assert_group_clean(home.path());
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

[zenoh.discovery]
enabled = false

[zenoh.unixpipe]
enabled = false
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
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let server = HttpServer::start(b"zenoh-payload".to_vec());
    let (daemon, router_port, daemon_name) = spawn_zenoh_router_daemon();
    let mut daemon = ChildGuard::new(daemon);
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

    let start_forward = |extra_args: &[&str]| {
        let port = allocate_quiet_listen_port();
        let child = ChildGuard::new(
            Command::new(rdog_binary_path())
                .args([
                    "forward",
                    "--transport",
                    "zenoh",
                    "--namespace",
                    "lab",
                    "--entry-point",
                    &format!("tcp/127.0.0.1:{router_port}"),
                    &daemon_name,
                    &format!("{port}:{}", server.port),
                ])
                .args(extra_args)
                .env("HOME", test_isolated_home())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .expect("start Zenoh forward"),
        );
        assert!(
            wait_listening(port, Duration::from_secs(30)),
            "Zenoh forward listener 127.0.0.1:{port} never came up within 30s"
        );
        assert_eq!(
            read_http_body(port, "/zenoh"),
            r#"{"path":"/zenoh","ok":true}"#
        );
        (child, port)
    };

    let (mut child, listen_port) = start_forward(&[]);
    let (mut surviving, surviving_port) = start_forward(&[]);
    let listen = format!("127.0.0.1:{listen_port}");
    let forward = forward_snapshots()
        .into_iter()
        .find(|item| item["listen"] == listen)
        .expect("Zenoh forward listed");
    let id = forward["id"].as_str().expect("forward id");
    let close = Command::new(rdog_binary_path())
        .args(["forward", "--close", id])
        .env("HOME", test_isolated_home())
        .output()
        .expect("close Zenoh forward");
    assert!(close.status.success(), "{close:?}");
    assert!(wait_not_listening(listen_port, Duration::from_secs(5)));
    assert!(wait_for_zenoh_forward_exit(&mut child, Duration::from_secs(5), "--close").success());
    assert!(
        wait_until(Duration::from_secs(5), || {
            collected
                .lock()
                .unwrap()
                .contains("zenoh session bridge closed:")
        }),
        "daemon did not log closing the session bridge"
    );
    assert!(forward_snapshots().iter().all(|item| item["id"] != id));

    let ttl_started = Instant::now();
    let (mut expiring, expiring_port) = start_forward(&["--ttl", "10s"]);
    assert!(wait_for_zenoh_forward_exit(&mut expiring, Duration::from_secs(15), "TTL").success());
    assert!(ttl_started.elapsed() >= Duration::from_secs(10));
    assert!(wait_not_listening(expiring_port, Duration::from_secs(5)));
    assert_eq!(
        read_http_body(surviving_port, "/zenoh"),
        r#"{"path":"/zenoh","ok":true}"#
    );

    daemon.kill().expect("simulate losing the owned daemon");
    daemon.wait().expect("reap the owned daemon");
    assert!(
        !wait_for_zenoh_forward_exit(&mut surviving, Duration::from_secs(5), "disconnect")
            .success()
    );
    assert!(wait_not_listening(surviving_port, Duration::from_secs(5)));
}

fn wait_for_zenoh_forward_exit(
    child: &mut Child,
    timeout: Duration,
    reason: &str,
) -> std::process::ExitStatus {
    let mut status = None;
    assert!(
        wait_until(timeout, || {
            status = child.try_wait().expect("check Zenoh forward exit");
            status.is_some()
        }),
        "Zenoh forward client did not exit after {reason} within {timeout:?}"
    );
    status.expect("observed exit status")
}

// ---------------------------------------------------------------------------
// daemon 侧拨号策略 (dial_policy)
// ---------------------------------------------------------------------------

/// `dial_policy = "any"`: 客户端**不再需要** `--allow-remote-host`, 直接建立转发。
#[test]
fn forward_should_dial_remote_host_under_daemon_any_policy() {
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let remote_ip = require_non_loopback_ipv4();
    let server = HttpServer::start_on(&format!("{remote_ip}:0"), b"daemon-any".to_vec());
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon_with_env(
        daemon_port,
        &[("RDOG_FORWARD__DIAL_POLICY", "any")],
    ));
    assert_daemon_ready(daemon_port);

    let (mut forward, receipt, listen_port) =
        spawn_forward_on_a_quiet_port(daemon_port, &format!("{remote_ip}:{}", server.port), &[]);
    assert!(
        receipt.contains("dial_policy=daemon_any"),
        "回执必须写清是 daemon 的 any 策略放行的: {receipt}"
    );
    assert_forward_listening(&forward, listen_port);

    let body = read_http_body(listen_port, "/hello");
    assert_eq!(body, r#"{"path":"/hello","ok":true}"#);

    forward.stop();
    let _ = daemon.kill();
}

/// 旧开关 `allow_non_loopback_dial = true` 仍然工作, 等价 `dial_policy = "any"`。
#[test]
fn forward_should_keep_legacy_allow_non_loopback_dial_working() {
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let remote_ip = require_non_loopback_ipv4();
    let server = HttpServer::start_on(&format!("{remote_ip}:0"), b"legacy".to_vec());
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon_with_env(
        daemon_port,
        &[("RDOG_FORWARD__ALLOW_NON_LOOPBACK_DIAL", "true")],
    ));
    assert_daemon_ready(daemon_port);

    let (mut forward, receipt, listen_port) =
        spawn_forward_on_a_quiet_port(daemon_port, &format!("{remote_ip}:{}", server.port), &[]);
    assert!(
        receipt.contains("dial_policy=daemon_any"),
        "老配置必须映射成 any, 且不需要客户端开关: {receipt}"
    );
    assert_forward_listening(&forward, listen_port);
    assert_eq!(
        read_http_body(listen_port, "/legacy"),
        r#"{"path":"/legacy","ok":true}"#
    );

    forward.stop();
    let _ = daemon.kill();
}

/// `allow_hosts` 命中放行、不命中拒绝, 且拒绝原因码点名的是白名单策略本身。
#[test]
fn forward_should_admit_allow_hosts_and_name_the_policy_on_miss() {
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let remote_ip = require_non_loopback_ipv4();
    let server = HttpServer::start_on(&format!("{remote_ip}:0"), b"allow-hosts".to_vec());

    // 命中: 只放开这一个 /32。
    let daemon_port = allocate_tcp_port();
    let mut hit_daemon = ChildGuard::new(spawn_control_daemon_with_env(
        daemon_port,
        &[
            ("RDOG_FORWARD__DIAL_POLICY", "allow_hosts"),
            (
                "RDOG_FORWARD__ALLOW_HOSTS",
                &format!("[\"{remote_ip}/32\"]"),
            ),
        ],
    ));
    assert_daemon_ready(daemon_port);

    let (mut forward, receipt, listen_port) =
        spawn_forward_on_a_quiet_port(daemon_port, &format!("{remote_ip}:{}", server.port), &[]);
    assert!(
        receipt.contains("dial_policy=daemon_allow_hosts"),
        "命中白名单的回执要写清依据: {receipt}"
    );
    assert_forward_listening(&forward, listen_port);
    assert_eq!(
        read_http_body(listen_port, "/hit"),
        r#"{"path":"/hit","ok":true}"#
    );
    forward.stop();
    let _ = hit_daemon.kill();

    // 不命中: 白名单换成一段肯定不含该地址的网段。
    let miss_cidr = if remote_ip.to_string().starts_with("192.0.2.") {
        "10.255.0.0/16"
    } else {
        "192.0.2.0/24"
    };
    let miss_port = allocate_tcp_port();
    let mut miss_daemon = ChildGuard::new(spawn_control_daemon_with_env(
        miss_port,
        &[
            ("RDOG_FORWARD__DIAL_POLICY", "allow_hosts"),
            ("RDOG_FORWARD__ALLOW_HOSTS", &format!("[\"{miss_cidr}\"]")),
        ],
    ));
    assert_daemon_ready(miss_port);

    let stderr =
        run_forward_expecting_exit(miss_port, &format!("{remote_ip}:{}", server.port), &[]);
    assert!(
        stderr.contains("forward_remote_host_not_allowed"),
        "不命中必须是白名单专属原因码, 不能是笼统 policy_denied: {stderr}"
    );
    assert!(
        stderr.contains("allow_hosts") && stderr.contains(&remote_ip.to_string()),
        "拒绝理由要点明白名单与被拒地址: {stderr}"
    );
    assert!(
        !stderr.contains("forward_remote_policy_denied"),
        "白名单拒绝不许被读成 loopback 策略拒绝: {stderr}"
    );
    let _ = miss_daemon.kill();
}

/// `@capabilities.port_forward` 在三种策略下各给出正确读数。
#[test]
fn forward_capabilities_should_report_the_daemon_dial_policy() {
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let cases: [(&str, &[(&str, &str)], &str); 3] = [
        ("loopback_only", &[], r#""dial_policy":"loopback_only""#),
        (
            "any",
            &[("RDOG_FORWARD__DIAL_POLICY", "any")],
            r#""dial_policy":"any""#,
        ),
        (
            "allow_hosts",
            &[
                ("RDOG_FORWARD__DIAL_POLICY", "allow_hosts"),
                ("RDOG_FORWARD__ALLOW_HOSTS", r#"["10.0.0.0/8"]"#),
            ],
            r#""allow_hosts":["10.0.0.0/8"]"#,
        ),
    ];

    for (label, env, marker) in cases {
        let daemon_port = allocate_tcp_port();
        let mut daemon = ChildGuard::new(spawn_control_daemon_with_env(daemon_port, env));
        assert_daemon_ready(daemon_port);

        let output = Command::new(rdog_binary_path())
            .args([
                "control",
                "127.0.0.1",
                &daemon_port.to_string(),
                "@capabilities",
            ])
            .env("HOME", test_isolated_home())
            .stdin(Stdio::null())
            .output()
            .expect("capabilities should run");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let port_forward = stdout
            .split(r#""port_forward":{"#)
            .nth(1)
            .unwrap_or_else(|| panic!("{label}: port_forward capability missing: {stdout}"));
        assert!(
            port_forward.contains(r#""status":"available""#),
            "{label}: port_forward not available: {port_forward}"
        );
        assert!(
            stdout.contains(marker),
            "{label}: expected {marker} in port_forward: {stdout}"
        );
        let _ = daemon.kill();
    }
}

/// 策略拒绝必须发生在解析之前: 必然被拒的目标不该在 daemon 上做一次 DNS 查询,
/// 也不该把拒绝原因变成 `forward_remote_host_invalid`。
#[test]
fn forward_should_reject_policy_before_resolving_the_target() {
    // 真进程名额: 同时最多 MAX_CONCURRENT_PROCESS_TESTS 个用例在起 daemon/forward。
    let _slot = process_slot();
    let daemon_port = allocate_tcp_port();
    let mut daemon = ChildGuard::new(spawn_control_daemon(daemon_port));
    assert_daemon_ready(daemon_port);

    // `.invalid` 是 RFC 2606 保留的必然 NXDOMAIN; 旧实现会先解析、再报 host_invalid。
    let stderr = run_forward_expecting_exit(daemon_port, "no-such-host.invalid:80", &[]);
    assert!(
        stderr.contains("forward_remote_policy_denied"),
        "loopback_only 下的拒绝必须来自策略, 不是解析失败: {stderr}"
    );
    assert!(
        !stderr.contains("forward_remote_host_invalid"),
        "解析失败不许盖掉策略拒绝: {stderr}"
    );

    // 放开模式确实需要解析: 解析不了就是 host_invalid (这是实话, 不是策略拒绝)。
    let any_port = allocate_tcp_port();
    let mut any_daemon = ChildGuard::new(spawn_control_daemon_with_env(
        any_port,
        &[("RDOG_FORWARD__DIAL_POLICY", "any")],
    ));
    assert_daemon_ready(any_port);
    let stderr = run_forward_expecting_exit(any_port, "no-such-host.invalid:80", &[]);
    assert!(
        stderr.contains("forward_remote_host_invalid"),
        "any 策略下解析失败应报地址非法: {stderr}"
    );

    let _ = daemon.kill();
    let _ = any_daemon.kill();
}
