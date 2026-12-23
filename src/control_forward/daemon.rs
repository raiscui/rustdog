//! daemon 侧: 认领一条 `@forward` 会话, 为每条 `@forward-connect` 拨一条远端连接。
//!
//! 数据面与控制面在**同一条会话帧流**上, 所以这里的读循环必须便宜:
//! - `@ping` 就地回 pong, 不进任何队列;
//! - 每流的独立写线程处理 socket 写入。信用耗尽时只暂停对应流的读线程。

use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::Receiver,
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use crate::control_frames::{
    ControlFrame, ForwardClosedFrame, ForwardConnectFailedFrame, ForwardConnectFrame,
    ForwardConnectedFrame, ForwardCreditFrame, ForwardDataFrame, ForwardEofFrame,
    ForwardReadyFrame, ForwardStreamClosedFrame,
};
use crate::control_protocol::ForwardOpenRequest;

use super::{
    dial_error_code, now_rfc3339,
    stream::{Stream, StreamCommand, MAX_WINDOW_CHUNKS},
    ForwardEndpoint, ForwardPolicy, DIAL_TIMEOUT, FORWARD_CHUNK_BYTES,
};

/// 会话出站帧的发送口。
pub(crate) type FrameSink = Arc<dyn Fn(&ControlFrame) -> io::Result<()> + Send + Sync>;

/// 会话级计数 (供日志与后续 `@forward-status` 复用)。
#[derive(Debug, Default)]
struct ForwardCounters {
    bytes_up: AtomicU64,
    bytes_down: AtomicU64,
    streams_total: AtomicU64,
    streams_open: AtomicU64,
}

/// 一次 `@forward` 会话的 daemon 侧状态。
pub(crate) struct DaemonForward {
    forward_id: String,
    remote: ForwardEndpoint,
    /// 会话建立时解析一次, 准入判的就是这一份; 每条流只拨这里的地址 (不再解析)。
    resolved: Vec<SocketAddr>,
    sink: FrameSink,
    streams: Mutex<HashMap<u32, Arc<Stream>>>,
    emit_guard: Mutex<bool>,
    counters: ForwardCounters,
    shutting_down: AtomicBool,
}

impl DaemonForward {
    fn emit(&self, frame: &ControlFrame) -> io::Result<()> {
        let closed = self
            .emit_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "forward session closed",
            ));
        }
        (self.sink)(frame)
    }

    fn emit_closed(&self, frame: &ControlFrame) -> io::Result<()> {
        let mut closed = self
            .emit_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *closed {
            return Ok(());
        }
        *closed = true;
        (self.sink)(frame)
    }

    fn new(
        forward_id: String,
        remote: ForwardEndpoint,
        resolved: Vec<SocketAddr>,
        sink: FrameSink,
    ) -> Self {
        Self {
            forward_id,
            remote,
            resolved,
            sink,
            streams: Mutex::new(HashMap::new()),
            emit_guard: Mutex::new(false),
            counters: ForwardCounters::default(),
            shutting_down: AtomicBool::new(false),
        }
    }
}

/// 会话结束的原因 (供上层决定是否继续沿用这条控制连接)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ForwardSessionEnd {
    /// 客户端 `@forward-close` / TTL 到期, 连接可继续用于其他控制请求。
    Closed { reason: &'static str },
    /// 控制连接读结束 (对端断开), 调用方应结束本连接。
    ControlClosed,
}

/// 把一次 `@forward` 请求变成一条会话。
///
/// - `read_line`: 阻塞读一条控制会话帧; `Ok(None)` = 对端关闭。
/// - `on_other_line`: 非 forward 帧 (例如 `@ping`) 的处理口, 返回 `Some(wire)` 时原样回写。
pub(crate) fn run_forward_session<R, H>(
    request: ForwardOpenRequest,
    policy: &ForwardPolicy,
    active_sessions: &AtomicU64,
    sink: FrameSink,
    mut read_line: R,
    mut on_other_line: H,
) -> io::Result<ForwardSessionEnd>
where
    R: FnMut() -> io::Result<Option<String>>,
    H: FnMut(&str) -> io::Result<Option<String>>,
{
    let remote = ForwardEndpoint::parse(&request.remote).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{{\"error_code\":\"{}\",\"error\":\"{}\"}}",
                super::ERROR_REMOTE_HOST_INVALID,
                err
            ),
        )
    })?;

    // 策略拒绝先于解析: `loopback_only` 的 daemon 不该为一个必然被拒的目标做 DNS
    // 查询, 否则拒绝原因会被解析失败盖成 `forward_remote_host_invalid`。
    if let Some((code, message)) = policy.precheck_denial(&remote, request.allow_non_loopback_dial)
    {
        log::warn!(
            "forward non-loopback dial denied: target={}, config_dial_policy={}, resolved=not_resolved, client_declared={}, code={code}",
            remote.display(),
            policy.dial_policy_name(),
            request.allow_non_loopback_dial
        );
        return Err(rejection_error(code, &message));
    }

    // 解析只做一次: 准入与拨号共用这一份地址。判定之后再解析一次就是 TOCTOU ——
    // 中间把 hosts/DNS 改掉, 拨的就不是判定过的那几个地址了。
    let resolved = policy.resolve(&remote).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{{\"error_code\":\"{}\",\"error\":\"{}\"}}",
                super::ERROR_REMOTE_HOST_INVALID,
                json_escape(&err.to_string())
            ),
        )
    })?;

    let dial_policy = policy
        .admit_dial(&remote, &resolved, request.allow_non_loopback_dial)
        .map_err(|(code, message)| {
            if !remote.is_loopback() {
                log::warn!(
                    "forward non-loopback dial denied: target={}, config_dial_policy={}, resolved={}, client_declared={}, code={code}",
                    remote.display(),
                    policy.dial_policy_name(),
                    describe_addrs(&resolved),
                    request.allow_non_loopback_dial
                );
            }
            rejection_error(code, &message)
        })?;

    let ttl = policy.resolve_ttl(request.ttl_ms).map_err(|message| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{{\"error_code\":\"{}\",\"error\":\"{}\"}}",
                super::ERROR_TTL_OUT_OF_RANGE,
                json_escape(&message)
            ),
        )
    })?;

    // 占坑必须原子: 「先 load 再 fetch_add」会让两个并发连接都看到 max-1。
    let max_sessions = policy.max_sessions as u64;
    if active_sessions
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
            (current < max_sessions).then_some(current + 1)
        })
        .is_err()
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "{{\"error_code\":\"{}\",\"error\":\"并发 forward 会话已达上限 {}\"}}",
                super::ERROR_SESSION_LIMIT,
                policy.max_sessions
            ),
        ));
    }

    let forward_id = uuid::Uuid::new_v4().to_string();
    let forward = Arc::new(DaemonForward::new(
        forward_id.clone(),
        remote.clone(),
        resolved.clone(),
        sink,
    ));

    let listen = request
        .listen
        .clone()
        .unwrap_or_else(|| format!("127.0.0.1:{}", remote.port));
    let exposed = listen
        .parse::<std::net::SocketAddr>()
        .map(|addr| !addr.ip().is_loopback())
        .unwrap_or(false);

    let _session_guard = SessionGuard {
        active: active_sessions,
        forward: Arc::clone(&forward),
    };

    static INSTANCE_ID: std::sync::LazyLock<uuid::Uuid> =
        std::sync::LazyLock::new(uuid::Uuid::new_v4);
    forward.emit(&ControlFrame::ForwardReady(ForwardReadyFrame {
        forward_id: forward_id.clone(),
        listen,
        remote: remote.display(),
        ttl_ms: ttl.as_millis() as u64,
        dial_policy: dial_policy.to_owned(),
        exposed,
        expires_at: now_rfc3339_after(ttl),
        daemon_instance_id: request
            .require_daemon_instance
            .then(|| INSTANCE_ID.to_string()),
    }))?;
    log::info!(
        "forward session ready: forward_id={}, remote={}, ttl_ms={}, dial_policy={}",
        forward_id,
        remote.display(),
        ttl.as_millis(),
        dial_policy
    );
    if !remote.is_loopback() {
        // 非 loopback 拨号的留痕: 谁、拨到哪、依据哪条策略、判定时解析成什么地址。
        log::info!(
            "forward non-loopback dial admitted: forward_id={}, target={}, dial_policy={}, config_dial_policy={}, resolved={}, client_declared={}",
            forward_id,
            remote.display(),
            dial_policy,
            policy.dial_policy_name(),
            describe_addrs(&resolved),
            request.allow_non_loopback_dial
        );
    }

    let deadline = Instant::now() + ttl;
    let end: ForwardSessionEnd;
    let mut window = None;

    loop {
        if Instant::now() >= deadline {
            end = ForwardSessionEnd::Closed {
                reason: "ttl_expired",
            };
            break;
        }

        let Some(line) = read_line()? else {
            end = ForwardSessionEnd::ControlClosed;
            break;
        };
        // Zenoh session bridge 的读超时用空行表示「这一轮没消息」, 不是帧。
        if line.trim().is_empty() {
            continue;
        }

        match handle_session_line(&forward, &line, &mut window)? {
            LineAction::Close => {
                end = ForwardSessionEnd::Closed {
                    reason: "client_close",
                };
                break;
            }
            LineAction::Handled => {}
            LineAction::Other => {
                if let Some(wire) = on_other_line(&line)? {
                    forward.emit(&ControlFrame::ResponseLine(wire))?;
                }
            }
        }
    }

    let reason = match end {
        ForwardSessionEnd::Closed { reason } => reason,
        ForwardSessionEnd::ControlClosed => "control_disconnect",
    };
    shutdown_all(&forward);
    forward.emit_closed(&ControlFrame::ForwardClosed(ForwardClosedFrame {
        forward_id: forward_id.clone(),
        reason: reason.to_owned(),
        ended_at: now_rfc3339(),
    }))?;
    log::info!(
        "forward session ended: forward_id={}, reason={reason}, streams_open={}, bytes_up={}, bytes_down={}",
        forward_id,
        forward.counters.streams_open.load(Ordering::SeqCst),
        forward.counters.bytes_up.load(Ordering::SeqCst),
        forward.counters.bytes_down.load(Ordering::SeqCst)
    );

    Ok(end)
}

struct SessionGuard<'a> {
    active: &'a AtomicU64,
    forward: Arc<DaemonForward>,
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
        // 兜底: 任何提前 return 都不许把 stream 线程留在半开状态。
        shutdown_all(&self.forward);
    }
}

/// 一条会话帧的分类。
enum LineAction {
    Handled,
    /// 整条转发被客户端关掉。
    Close,
    /// 不是 forward 帧 (例如 `@ping`), 交给调用方处理。
    Other,
}

fn handle_session_line(
    forward: &Arc<DaemonForward>,
    line: &str,
    window: &mut Option<u32>,
) -> io::Result<LineAction> {
    let trimmed = line.trim_end_matches(['\r', '\n']);

    if trimmed.trim() == "@forward-close" || trimmed.starts_with("@forward-close:") {
        return Ok(LineAction::Close);
    }

    if let Some(payload) = trimmed.strip_prefix("@forward-credit ") {
        if payload.contains("\"ready\"") {
            return Ok(LineAction::Handled);
        }
    }

    if let Some(frame) = ForwardCreditFrame::parse_wire_message(trimmed)? {
        if frame.forward_id == forward.forward_id {
            if let Some(stream_id) = frame.stream_id {
                if let Some(slot) = stream_slot(forward, stream_id) {
                    slot.grant_credit(frame.chunks)?;
                }
            } else if window.is_none() && forward.counters.streams_total.load(Ordering::SeqCst) == 0
            {
                if frame.chunks == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "empty forward credit window",
                    ));
                }
                let chunks = frame.chunks.min(MAX_WINDOW_CHUNKS);
                *window = Some(chunks);
                forward.emit(&ControlFrame::ForwardCredit(ForwardCreditFrame {
                    chunks,
                    ..frame
                }))?;
            }
        }
        return Ok(LineAction::Handled);
    }

    if let Some(frame) = ForwardConnectFrame::parse_wire_message(trimmed)? {
        if frame.forward_id == forward.forward_id {
            open_stream(forward, frame.stream_id, *window);
        }
        return Ok(LineAction::Handled);
    }

    if let Some(payload) = trimmed.strip_prefix("@forward-data ") {
        let frame = ForwardDataFrame::parse_object_payload(payload)?;
        if frame.forward_id != forward.forward_id || frame.data.is_empty() {
            return Ok(LineAction::Handled);
        }
        let Ok(bytes) = base64_decode(&frame.data) else {
            log::warn!(
                "forward data frame 的 base64 无法解码, 丢弃: forward_id={}, stream_id={}",
                frame.forward_id,
                frame.stream_id
            );
            return Ok(LineAction::Handled);
        };
        forward
            .counters
            .bytes_up
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        push_stream_command(forward, frame.stream_id, StreamCommand::Data(bytes))?;
        return Ok(LineAction::Handled);
    }

    if let Some(payload) = trimmed.strip_prefix("@forward-eof ") {
        let frame = ForwardEofFrame::parse_object_payload(payload)?;
        if frame.forward_id == forward.forward_id {
            push_stream_command(forward, frame.stream_id, StreamCommand::Eof)?;
        }
        return Ok(LineAction::Handled);
    }

    if let Some(payload) = trimmed.strip_prefix("@forward-stream-closed ") {
        let frame = ForwardStreamClosedFrame::parse_object_payload(payload)?;
        if frame.forward_id == forward.forward_id {
            close_stream(forward, frame.stream_id, &frame.reason);
        }
        return Ok(LineAction::Handled);
    }

    Ok(LineAction::Other)
}

/// 转发会话期间非 forward 帧的处理口。
///
/// `@ping` / `@capabilities` 就地回答 (控制面不许被转发流量饿死); 其它控制指令一律
/// 回「这条会话在转发」而不是执行 —— 执行会占住这条读循环, 把数据面一起停住。
pub(crate) fn reply_for_non_forward_line<E: crate::control_actions::ControlActionExecutor>(
    line: &str,
    shell: &str,
    executor: &E,
) -> io::Result<Option<String>> {
    use crate::control_protocol::{parse_control_line, ControlCommand, ControlParseResult};

    let request = match parse_control_line(line) {
        Ok(ControlParseResult::Control(request)) => request,
        Ok(ControlParseResult::LiteralShellLine(_)) => {
            return Ok(Some(crate::control_core::render_protocol_error_response(
                None,
                69,
                "转发会话上只接受 @forward-* 帧与 @ping; shell 行请另开一条连接",
            )))
        }
        Err(err) => {
            return Ok(Some(crate::control_core::render_protocol_error_response(
                None,
                64,
                &err.to_string(),
            )))
        }
    };

    match request.command {
        ControlCommand::Ping | ControlCommand::Capabilities => {
            let outcome = crate::control_core::execute_explicit_control_request(
                &request,
                shell,
                executor,
                &crate::cancellation::CancelRegistry::new(),
            );
            Ok(outcome
                .outbound_frames
                .into_iter()
                .find_map(|frame| match frame {
                    ControlFrame::ResponseLine(line) => Some(line),
                    _ => None,
                }))
        }
        _ => Ok(Some(crate::control_core::render_protocol_error_response(
            request.request_id,
            69,
            "这条控制会话正在转发端口; 其它控制指令请在另一条连接上发",
        ))),
    }
}

fn stream_slot(forward: &DaemonForward, stream_id: u32) -> Option<Arc<Stream>> {
    forward.streams.lock().ok()?.get(&stream_id).cloned()
}

fn push_stream_command(
    forward: &DaemonForward,
    stream_id: u32,
    command: StreamCommand,
) -> io::Result<()> {
    if let Some(slot) = stream_slot(forward, stream_id) {
        if !slot.push(command)? {
            log::warn!(
                "forward stream 积压超过写队列上限, 关闭该流: forward_id={}, stream_id={stream_id}",
                forward.forward_id
            );
            close_stream(forward, stream_id, "stream_overloaded");
        }
    }
    Ok(())
}

fn open_stream(forward: &Arc<DaemonForward>, stream_id: u32, window: Option<u32>) {
    let mut streams = match forward.streams.lock() {
        Ok(streams) => streams,
        Err(_) => return,
    };
    if streams.contains_key(&stream_id) {
        return;
    }
    if streams.len() >= super::MAX_STREAMS_PER_SESSION {
        drop(streams);
        let _ = forward.emit(&ControlFrame::ForwardConnectFailed(
            ForwardConnectFailedFrame {
                forward_id: forward.forward_id.clone(),
                stream_id,
                code: super::STREAM_LIMIT.to_owned(),
                message: format!(
                    "单条转发会话最多 {} 条并发流",
                    super::MAX_STREAMS_PER_SESSION
                ),
            },
        ));
        return;
    }

    let (slot, rx) = Stream::new(window);
    streams.insert(stream_id, Arc::clone(&slot));
    forward
        .counters
        .streams_total
        .fetch_add(1, Ordering::SeqCst);
    forward.counters.streams_open.fetch_add(1, Ordering::SeqCst);
    drop(streams);

    let forward = Arc::clone(forward);
    let thread_name = format!("rdog-forward-{}-{stream_id}", forward.forward_id);
    let spawned = thread::Builder::new().name(thread_name).spawn({
        let forward = Arc::clone(&forward);
        let slot = Arc::clone(&slot);
        move || run_stream(forward, slot, stream_id, rx)
    });
    if let Err(err) = spawned {
        log::warn!(
            "forward stream thread 起不来: forward_id={}, stream_id={stream_id}, error={err}",
            forward.forward_id
        );
        close_stream(&forward, stream_id, "local_reset");
    }
}

/// 一条 stream 的完整生命周期: 拨号 → (读线程 ‖ 写线程) → 收口。
fn run_stream(
    forward: Arc<DaemonForward>,
    slot: Arc<Stream>,
    stream_id: u32,
    rx: Receiver<StreamCommand>,
) {
    let socket = match dial(&forward.remote, &forward.resolved) {
        Ok(socket) => socket,
        Err(err) => {
            let code = dial_error_code(&err);
            log::info!(
                "forward dial failed: forward_id={}, stream_id={stream_id}, code={code}, error={err}",
                forward.forward_id
            );
            let _ = forward.emit(&ControlFrame::ForwardConnectFailed(
                ForwardConnectFailedFrame {
                    forward_id: forward.forward_id.clone(),
                    stream_id,
                    code: code.to_owned(),
                    message: err.to_string(),
                },
            ));
            close_stream(&forward, stream_id, "dial_failed");
            return;
        }
    };

    let _ = socket.set_nodelay(true);
    match slot.attach_socket(&socket) {
        Ok(true) => {}
        Ok(false) => return,
        Err(_) => {
            close_stream(&forward, stream_id, "local_reset");
            return;
        }
    }
    if forward
        .emit(&ControlFrame::ForwardConnected(ForwardConnectedFrame {
            forward_id: forward.forward_id.clone(),
            stream_id,
            remote_addr: socket.peer_addr().ok().map(|addr| addr.to_string()),
        }))
        .is_err()
    {
        close_stream(&forward, stream_id, "control_disconnect");
        return;
    }

    let read_socket = match socket.try_clone() {
        Ok(socket) => socket,
        Err(err) => {
            log::warn!(
                "forward stream 读侧复制 socket 失败: forward_id={}, stream_id={stream_id}, error={err}",
                forward.forward_id
            );
            close_stream(&forward, stream_id, "local_reset");
            return;
        }
    };
    // Windows 上 shutdown 叫不醒另一句柄上阻塞的 read; 定时醒来才能看到 closed。
    let _ = read_socket.set_read_timeout(Some(Duration::from_millis(250)));

    let reader = {
        let forward = Arc::clone(&forward);
        let slot = Arc::clone(&slot);
        thread::Builder::new().spawn(move || read_remote(forward, slot, stream_id, read_socket))
    };
    let reader = match reader {
        Ok(handle) => handle,
        Err(err) => {
            log::warn!(
                "forward stream 读线程起不来: forward_id={}, stream_id={stream_id}, error={err}",
                forward.forward_id
            );
            let _ = socket.shutdown(Shutdown::Both);
            close_stream(&forward, stream_id, "local_reset");
            return;
        }
    };

    let mut socket = socket;
    while let Ok(command) = rx.recv() {
        if slot.closed.load(Ordering::SeqCst) {
            break;
        }
        match command {
            StreamCommand::Data(bytes) => {
                if let Err(err) = socket.write_all(&bytes) {
                    log::debug!(
                        "forward stream 写远端失败: forward_id={}, stream_id={stream_id}, error={err}",
                        forward.forward_id
                    );
                    let _ = socket.shutdown(Shutdown::Both);
                    close_stream(&forward, stream_id, "remote_reset");
                    let _ = reader.join();
                    return;
                }
                if let Some(frame) = slot.credit_after_write(&forward.forward_id, stream_id) {
                    if forward.emit(&frame).is_err() {
                        close_stream(&forward, stream_id, "control_disconnect");
                        break;
                    }
                }
            }
            StreamCommand::Eof => {
                let _ = socket.shutdown(Shutdown::Write);
                slot.write_eof.store(true, Ordering::SeqCst);
                // 半关闭是两段: 远端已经 EOF 过 (读线程发了 `@forward-eof`) 且本端也
                // 收到 EOF, 这条流才真的结束。
                if slot.read_eof.load(Ordering::SeqCst) {
                    break;
                }
            }
            StreamCommand::Close => break,
        }
    }

    // 两个方向的 EOF 都到齐: 收尾时不再等队列 (已经排空)。
    let _ = socket.shutdown(Shutdown::Both);
    let _ = reader.join();
    close_stream(&forward, stream_id, "peer_closed");
}

fn read_remote(
    forward: Arc<DaemonForward>,
    slot: Arc<Stream>,
    stream_id: u32,
    mut socket: TcpStream,
) {
    let mut buffer = vec![0_u8; FORWARD_CHUNK_BYTES];
    while slot.wait_to_read() {
        match socket.read(&mut buffer) {
            Ok(0) => {
                // 远端不再发字节: 只关自己这一半, 等客户端的 `@forward-eof` 才收流。
                // 就地 close 会把客户端还在上传的字节丢掉 (spec 的半关闭契约)。
                if slot.closed.load(Ordering::SeqCst) {
                    return;
                }
                slot.read_eof.store(true, Ordering::SeqCst);
                if slot.closed.load(Ordering::SeqCst) {
                    return;
                }
                let _ = forward.emit(&ControlFrame::ForwardEof(ForwardEofFrame {
                    forward_id: forward.forward_id.clone(),
                    stream_id,
                }));
                if slot.write_eof.load(Ordering::SeqCst) {
                    close_stream(&forward, stream_id, "peer_closed");
                }
                return;
            }
            Ok(len) => {
                if !slot.spend_credit() {
                    return;
                }
                forward
                    .counters
                    .bytes_down
                    .fetch_add(len as u64, Ordering::SeqCst);
                let frame = ControlFrame::ForwardData(ForwardDataFrame {
                    forward_id: forward.forward_id.clone(),
                    stream_id,
                    data: base64_encode(&buffer[..len]),
                });
                if forward.emit(&frame).is_err() {
                    close_stream(&forward, stream_id, "control_disconnect");
                    return;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if slot.closed.load(Ordering::SeqCst) {
                    return;
                }
                continue;
            }
            Err(err) => {
                log::debug!(
                    "forward stream 读远端失败: forward_id={}, stream_id={stream_id}, error={err}",
                    forward.forward_id
                );
                close_stream(&forward, stream_id, "remote_reset");
                return;
            }
        }
    }
}

fn remove_stream(forward: &DaemonForward, stream_id: u32) -> bool {
    let slot = forward
        .streams
        .lock()
        .ok()
        .and_then(|mut streams| streams.remove(&stream_id));
    if let Some(slot) = slot {
        forward.counters.streams_open.fetch_sub(1, Ordering::SeqCst);
        slot.close();
        true
    } else {
        false
    }
}

fn close_stream(forward: &DaemonForward, stream_id: u32, reason: &str) {
    if remove_stream(forward, stream_id) {
        let _ = forward.emit(&ControlFrame::ForwardStreamClosed(
            ForwardStreamClosedFrame {
                forward_id: forward.forward_id.clone(),
                stream_id,
                reason: reason.to_owned(),
            },
        ));
    }
}

fn shutdown_all(forward: &Arc<DaemonForward>) {
    if forward.shutting_down.swap(true, Ordering::SeqCst) {
        return;
    }
    let stream_ids = forward
        .streams
        .lock()
        .map(|streams| streams.keys().copied().collect::<Vec<_>>())
        .unwrap_or_default();
    for stream_id in stream_ids {
        remove_stream(forward, stream_id);
    }
}

/// 只拨**准入时判定过**的那几个地址。
///
/// 这里刻意不解析: `addrs` 来自会话建立的唯一一次解析。再解析一次就等于把
/// 「判定的是 A、拨的是 B」这个窗口重新打开。
fn dial(remote: &ForwardEndpoint, addrs: &[SocketAddr]) -> io::Result<TcpStream> {
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect_timeout(addr, DIAL_TIMEOUT) {
            Ok(socket) => return Ok(socket),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("端点没有任何可用地址: {}", remote.display()),
        )
    }))
}

fn describe_addrs(addrs: &[SocketAddr]) -> String {
    addrs
        .iter()
        .map(|addr| addr.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// 策略拒绝的统一信封: 客户端靠 `error_code` 分流处置提示。
fn rejection_error(code: &str, message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{{\"error_code\":\"{code}\",\"error\":\"{}\"}}",
            json_escape(message)
        ),
    )
}

fn json_escape(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            ch if ch.is_control() => escaped.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => escaped.push(ch),
        }
    }
    escaped
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
    BASE64_STANDARD.encode(bytes)
}

fn base64_decode(text: &str) -> Result<Vec<u8>, base64::DecodeError> {
    use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
    BASE64_STANDARD.decode(text.as_bytes())
}

fn now_rfc3339_after(ttl: Duration) -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis())
        .unwrap_or_default()
        + ttl.as_millis();
    super::format_unix_millis(millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_forward::ForwardResolver;
    use crate::control_protocol::ForwardOpenRequest;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::channel;

    /// 准入之后换解析结果也不许改变拨号目标。
    ///
    /// 构造: 第一次解析给「真的在听的那个地址」(A, 白名单内), 之后每次解析给
    /// 一个不可达地址 (B)。实现如果按「判定用 A、拨号再解析成 B」写, 这条流就连不上;
    /// 实现如果是「只解析一次、只拨判定过的地址」, 流会连到 A 并读到 A 的内容。
    /// 解析次数同时被钉死为 1 —— 第二次解析本身就是缺陷。
    #[test]
    fn dial_must_use_the_addresses_judged_at_admission() {
        let server = TcpListener::bind("127.0.0.1:0").expect("server bind");
        let allowed: SocketAddr = server.local_addr().expect("addr");
        let denied: SocketAddr = "10.9.9.9:9".parse().expect("addr");
        let server_thread = thread::spawn(move || {
            if let Ok((mut socket, _)) = server.accept() {
                let _ = socket.write_all(b"pinned-ok");
                let _ = socket.shutdown(Shutdown::Write);
            }
        });

        let calls = Arc::new(AtomicUsize::new(0));
        let resolver_calls = Arc::clone(&calls);
        let resolver: ForwardResolver = Arc::new(move |_endpoint: &ForwardEndpoint| {
            let call = resolver_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![if call == 0 { allowed } else { denied }])
        });
        let policy = ForwardPolicy::from_config(&crate::config::ForwardConfig {
            dial_policy: Some(crate::config::ForwardDialPolicy::AllowHosts),
            allow_hosts: vec!["127.0.0.1/32".to_owned()],
            ..Default::default()
        })
        .with_resolver(resolver);

        let request = ForwardOpenRequest {
            remote: "svc.example:9222".to_owned(),
            listen: Some("127.0.0.1:0".to_owned()),
            ttl_ms: Some(30_000),
            allow_non_loopback_dial: false,
            require_daemon_instance: false,
        };

        let (frame_tx, frame_rx) = channel::<ControlFrame>();
        let sink: FrameSink = Arc::new(move |frame: &ControlFrame| {
            frame_tx
                .send(frame.clone())
                .map_err(|_| io::Error::other("frames closed"))
        });
        let (line_tx, line_rx) = channel::<Option<String>>();
        let active = AtomicU64::new(0);
        let session = thread::spawn(move || {
            let mut read_line = || {
                Ok(line_rx
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap_or(None))
            };
            run_forward_session(request, &policy, &active, sink, &mut read_line, |_line| {
                Ok(None)
            })
        });

        let ready = next_carrying_frame(&frame_rx, |frame| match frame {
            ControlFrame::ForwardReady(ready) => Some(ready.forward_id.clone()),
            _ => None,
        })
        .expect("session must open under allow_hosts");
        line_tx
            .send(Some(format!(
                "@forward-connect {{\"forward_id\":\"{ready}\",\"stream_id\":1}}"
            )))
            .expect("connect line");
        let connected = next_carrying_frame(&frame_rx, |frame| match frame {
            ControlFrame::ForwardConnected(connected) => connected.remote_addr.clone(),
            ControlFrame::ForwardConnectFailed(failed) => {
                Some(format!("failed:{}:{}", failed.code, failed.message))
            }
            _ => None,
        })
        .expect("stream must connect");
        assert_eq!(
            connected,
            allowed.to_string(),
            "拨号必须落在准入判定的那个地址上"
        );

        // 让服务端把字节搬回来, 证明这条流真的连通。
        let payload = next_carrying_frame(&frame_rx, |frame| match frame {
            ControlFrame::ForwardData(data) if data.stream_id == 1 => {
                Some(base64_decode(&data.data).unwrap_or_default())
            }
            _ => None,
        })
        .expect("server bytes must come back");
        assert_eq!(payload, b"pinned-ok".to_vec());

        line_tx.send(Some("@forward-close".to_owned())).ok();
        let _ = session.join().expect("session thread");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "准入解析只许发生一次; 第二次解析就是 TOCTOU 窗口"
        );
        let _ = server_thread.join();
    }

    fn next_carrying_frame<T>(
        frames: &Receiver<ControlFrame>,
        mut extract: impl FnMut(&ControlFrame) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let Ok(frame) = frames.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            if let Some(value) = extract(&frame) {
                return Some(value);
            }
        }
        None
    }
}
