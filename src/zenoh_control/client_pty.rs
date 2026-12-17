use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use std::{
    io::{self, IsTerminal, Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use zenoh::Wait;

use super::session_payload::{render_session_close_payload, render_session_open_payload};
use crate::{
    control_frames::{
        ControlFrame, PtyAttachedFrame, PtyReadyFrame, PtyResizeFrame, PtyStdinFrame,
    },
    zenoh_identity::{
        build_session_to_control_key_with_root, build_session_to_daemon_key_with_root,
    },
};

/// 普通 line-control 请求在 session channel 上等待 final `@response` 的上限。
///
/// 这里故意不要复用 3 秒级的 Zenoh request timeout:
/// - request timeout 适合 target resolve / session open 这种网络控制面操作。
/// - `@window-activate`、`@script` 等普通控制指令可能包含真实 OS side-effect。
/// - Zenoh FIFO `recv_timeout()` 的 `Ok(None)` 是一次等待超时 tick,不是 subscriber closed。
const LINE_CONTROL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

/// Zenoh 侧的 `rdog forward` 客户端入口。
///
/// 与 PTY 共用同一条 session bridge; 差别只在帧语义 (多流 + 半关闭)。
pub(super) fn run_client_forward_over_session_bridge(
    session_bridge: ZenohClientSessionBridge,
    options: crate::control_forward::client::ForwardClientOptions,
) -> io::Result<crate::control_forward::client::ForwardRunEnd> {
    let ZenohClientSessionBridge {
        session_id,
        publisher,
        subscriber,
        session,
        to_daemon_key,
    } = session_bridge;
    let write_session = session.clone();
    let write_key = to_daemon_key.clone();
    let write: std::sync::Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync> =
        std::sync::Arc::new(move |line: &str| {
            write_session
                .put(write_key.as_str(), line.to_owned())
                .wait()
                .map(|_| ())
                .map_err(to_io_error)
        });

    let closing = Arc::new(AtomicBool::new(false));
    let read_closing = Arc::clone(&closing);
    let read_session = session.clone();
    let mut forward_ready = false;
    let mut saw_bridge = false;
    let read: Box<dyn FnMut() -> io::Result<Option<String>> + Send> = Box::new(move || {
        if read_closing.load(Ordering::Acquire) {
            return Ok(None);
        }
        match subscriber.recv_timeout(Duration::from_millis(250)) {
            Ok(Some(sample)) => match sample.payload().try_to_string() {
                Ok(payload) => {
                    if payload.starts_with("@forward-ready ") {
                        forward_ready = true;
                        saw_bridge = publisher
                            .matching_status()
                            .wait()
                            .map_err(to_io_error)?
                            .matching();
                    }
                    Ok(Some(payload.to_string()))
                }
                Err(err) => {
                    log::debug!("forward: zenoh payload 不是字符串: {err}");
                    Ok(Some(String::new()))
                }
            },
            Ok(None) => {
                if forward_ready {
                    let matched = publisher
                        .matching_status()
                        .wait()
                        .map_err(to_io_error)?
                        .matching();
                    if !matched
                        && (saw_bridge || read_session.info().routers_zid().wait().next().is_none())
                    {
                        return Ok(None);
                    }
                    saw_bridge |= matched;
                }
                Ok(Some(String::new()))
            }
            Err(err) => {
                log::debug!("forward: zenoh subscriber 已关闭: {err}");
                Ok(None)
            }
        }
    });

    let close_session = session;
    let close_key = to_daemon_key;
    let close: Box<dyn FnMut() -> io::Result<()> + Send> = Box::new(move || {
        let result = close_session
            .put(
                close_key.as_str(),
                render_session_close_payload(&session_id),
            )
            .wait()
            .map(|_| ())
            .map_err(to_io_error);
        closing.store(true, Ordering::Release);
        result
    });

    crate::control_forward::client::run_forward_client(
        crate::control_forward::client::ForwardClientIo { write, read, close },
        options,
    )
}

pub(super) struct ZenohClientSessionBridge {
    session_id: String,
    publisher: zenoh::pubsub::Publisher<'static>,
    subscriber:
        zenoh::pubsub::Subscriber<zenoh::handlers::FifoChannelHandler<zenoh::sample::Sample>>,
    session: zenoh::Session,
    to_daemon_key: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ZenohPtyStdinMode {
    RawTty,
    Pipe,
}

pub(super) fn build_client_session_bridge(
    session: &zenoh::Session,
    keyexpr_root: &str,
    namespace: &str,
    control_key: &str,
    timeout: Duration,
) -> io::Result<ZenohClientSessionBridge> {
    let session_id = uuid::Uuid::new_v4().to_string();
    let session_key = build_session_to_control_key_with_root(keyexpr_root, namespace, &session_id);
    let subscriber = session
        .declare_subscriber(session_key)
        .wait()
        .map_err(to_io_error)?;
    let to_daemon_key = build_session_to_daemon_key_with_root(keyexpr_root, namespace, &session_id);
    let publisher = session
        .declare_publisher(to_daemon_key.clone())
        .wait()
        .map_err(to_io_error)?;

    let mut bridge = ZenohClientSessionBridge {
        session_id,
        publisher,
        subscriber,
        session: session.clone(),
        to_daemon_key,
    };

    if let Err(err) =
        ensure_daemon_session_bridge_open(session, control_key, &bridge.session_id, timeout)
    {
        // 放弃会话时必须告诉 daemon 收尾 (RAI-564): ack 丢了不代表 daemon 没建 bridge,
        // 它那边已经登记了 session_id 并起了转发线程, 不通知就没人关。
        log::info!(
            "zenoh client session bridge 建不起来, best-effort 发 @session-close: session_id={}",
            bridge.session_id
        );
        let _ = close_client_session_bridge(&mut bridge);
        return Err(err);
    }

    Ok(bridge)
}

pub(super) fn close_client_session_bridge(
    session_bridge: &mut ZenohClientSessionBridge,
) -> io::Result<()> {
    session_bridge
        .publisher
        .put(render_session_close_payload(&session_bridge.session_id))
        .wait()
        .map_err(to_io_error)
}

fn wait_for_pty_ready_over_session_bridge(
    session_bridge: &mut ZenohClientSessionBridge,
    open_line: String,
) -> io::Result<PtyReadyFrame> {
    session_bridge
        .publisher
        .put(open_line)
        .wait()
        .map_err(to_io_error)?;

    let sample = session_bridge
        .subscriber
        .recv_timeout(Duration::from_secs(3600))
        .map_err(|err| io::Error::new(io::ErrorKind::TimedOut, err.to_string()))?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Zenoh PTY subscriber 在 ready 前关闭",
            )
        })?;
    let payload = sample.payload().try_to_string().map_err(to_io_error)?;
    match ControlFrame::parse_inbound_result_message(payload.as_ref())? {
        ControlFrame::PtyReady(frame) => Ok(frame),
        ControlFrame::ResponseLine(response) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Zenoh PTY open 返回了普通响应而不是 @pty-ready: {response}"),
        )),
        frame => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Zenoh PTY open 收到意外 frame: {}", frame.to_wire_message()),
        )),
    }
}

fn wait_for_pty_attached_over_session_bridge(
    session_bridge: &mut ZenohClientSessionBridge,
    attach_line: String,
) -> io::Result<PtyAttachedFrame> {
    session_bridge
        .publisher
        .put(attach_line)
        .wait()
        .map_err(to_io_error)?;

    let sample = session_bridge
        .subscriber
        .recv_timeout(Duration::from_secs(3600))
        .map_err(|err| io::Error::new(io::ErrorKind::TimedOut, err.to_string()))?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Zenoh PTY subscriber 在 attach 前关闭",
            )
        })?;
    let payload = sample.payload().try_to_string().map_err(to_io_error)?;
    match ControlFrame::parse_inbound_result_message(payload.as_ref())? {
        ControlFrame::PtyAttached(frame) => Ok(frame),
        ControlFrame::ResponseLine(response) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Zenoh PTY attach 返回了普通响应而不是 @pty-attached: {response}"),
        )),
        frame => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Zenoh PTY attach 收到意外 frame: {}",
                frame.to_wire_message()
            ),
        )),
    }
}

fn run_client_pty_over_session_bridge_threaded_stdin(
    subscriber: &mut zenoh::pubsub::Subscriber<
        zenoh::handlers::FifoChannelHandler<zenoh::sample::Sample>,
    >,
    input_session: zenoh::Session,
    input_key: String,
    ready: PtyReadyFrame,
    fail_on_nonzero_exit: bool,
    stdin_mode: ZenohPtyStdinMode,
) -> io::Result<()> {
    let input_session_id = ready.session_id.clone();
    let stop_input = Arc::new(AtomicBool::new(false));
    let input_stop_signal = Arc::clone(&stop_input);
    let stdin_session = input_session.clone();
    let stdin_key = input_key.clone();
    let mut input_thread = Some(thread::spawn(move || -> io::Result<()> {
        let mut stdin = io::stdin();
        let mut buffer = [0_u8; 4096];
        while !input_stop_signal.load(Ordering::Relaxed) {
            match stdin.read(&mut buffer) {
                Ok(0) if stdin_mode == ZenohPtyStdinMode::RawTty => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Ok(0) => return Ok(()),
                Ok(len) => {
                    log::debug!(
                        "Zenoh PTY client stdin produced bytes: pty_session_id={}, bytes={}",
                        input_session_id,
                        len
                    );
                    let frame = PtyStdinFrame {
                        session_id: input_session_id.clone(),
                        data: BASE64_STANDARD.encode(&buffer[..len]),
                    };
                    stdin_session
                        .put(stdin_key.as_str(), frame.to_wire_message())
                        .wait()
                        .map_err(to_io_error)?;
                    log::debug!(
                        "Zenoh PTY client stdin frame published: pty_session_id={}, bytes={}",
                        input_session_id,
                        len
                    );
                }
                Err(err)
                    if stdin_mode == ZenohPtyStdinMode::RawTty
                        && matches!(
                            err.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) =>
                {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }));
    let resize_thread = if stdin_mode == ZenohPtyStdinMode::RawTty {
        Some(spawn_zenoh_pty_resize_thread(
            input_session.clone(),
            input_key.clone(),
            ready.session_id.clone(),
            Arc::clone(&stop_input),
        ))
    } else {
        None
    };
    let mut resize_thread = resize_thread;

    let mut stdout = io::stdout();
    loop {
        match subscriber.recv_timeout(Duration::from_millis(25)) {
            Ok(Some(sample)) => {
                let payload = sample.payload().try_to_string().map_err(to_io_error)?;

                match ControlFrame::parse_inbound_result_message(payload.as_ref())? {
                    ControlFrame::PtyOutput(frame) if frame.session_id == ready.session_id => {
                        let bytes =
                            BASE64_STANDARD
                                .decode(frame.data.as_bytes())
                                .map_err(|err| {
                                    io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        format!("@pty-output base64 数据无法解码: {err}"),
                                    )
                                })?;
                        stdout.write_all(&bytes)?;
                        stdout.flush()?;
                    }
                    ControlFrame::PtyExit(frame) if frame.session_id == ready.session_id => {
                        stop_input.store(true, Ordering::Relaxed);
                        join_zenoh_pty_stdin_thread_for_terminal(&mut input_thread, stdin_mode)?;
                        join_zenoh_pty_resize_thread(&mut resize_thread)?;
                        if !fail_on_nonzero_exit || frame.exit_code == 0 {
                            return Ok(());
                        }
                        return Err(io::Error::other(format!(
                            "remote PTY exited with code {}",
                            frame.exit_code
                        )));
                    }
                    ControlFrame::PtyClosed(frame) if frame.session_id == ready.session_id => {
                        stop_input.store(true, Ordering::Relaxed);
                        join_zenoh_pty_stdin_thread_for_terminal(&mut input_thread, stdin_mode)?;
                        join_zenoh_pty_resize_thread(&mut resize_thread)?;
                        return Err(io::Error::other(format!(
                            "remote PTY closed before natural exit: {}",
                            frame.reason
                        )));
                    }
                    _ => {}
                }
            }
            Ok(None) => {}
            Err(err) => {
                return Err(zenoh_pty_subscriber_closed_before_terminal(
                    err,
                    &ready.session_id,
                ));
            }
        }

        join_finished_zenoh_pty_stdin_thread(&mut input_thread)?;
        join_finished_zenoh_pty_resize_thread(&mut resize_thread)?;
    }
}

fn spawn_zenoh_pty_resize_thread(
    session: zenoh::Session,
    input_key: String,
    pty_session_id: String,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<io::Result<()>> {
    thread::spawn(move || {
        let mut last_size = crate::pty_control::default_terminal_size();
        let (cols, rows) = last_size;
        let initial_frame = PtyResizeFrame {
            session_id: pty_session_id.clone(),
            cols,
            rows,
        };
        session
            .put(input_key.as_str(), initial_frame.to_wire_message())
            .wait()
            .map_err(to_io_error)?;

        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(200));
            let size = crate::pty_control::default_terminal_size();
            if size == last_size {
                continue;
            }

            last_size = size;
            let (cols, rows) = size;
            let frame = PtyResizeFrame {
                session_id: pty_session_id.clone(),
                cols,
                rows,
            };
            session
                .put(input_key.as_str(), frame.to_wire_message())
                .wait()
                .map_err(to_io_error)?;
            log::debug!(
                "Zenoh PTY client resize frame published: pty_session_id={}, cols={}, rows={}",
                pty_session_id,
                cols,
                rows
            );
        }

        Ok(())
    })
}

fn join_finished_zenoh_pty_resize_thread(
    resize_thread: &mut Option<thread::JoinHandle<io::Result<()>>>,
) -> io::Result<()> {
    if resize_thread
        .as_ref()
        .is_some_and(|handle| handle.is_finished())
    {
        return join_zenoh_pty_resize_thread(resize_thread);
    }

    Ok(())
}

fn join_zenoh_pty_resize_thread(
    resize_thread: &mut Option<thread::JoinHandle<io::Result<()>>>,
) -> io::Result<()> {
    let Some(handle) = resize_thread.take() else {
        return Ok(());
    };

    match handle.join() {
        Ok(result) => result,
        Err(_) => Err(io::Error::other("Zenoh PTY resize thread panicked")),
    }
}

fn join_zenoh_pty_stdin_thread_for_terminal(
    input_thread: &mut Option<thread::JoinHandle<io::Result<()>>>,
    stdin_mode: ZenohPtyStdinMode,
) -> io::Result<()> {
    if stdin_mode == ZenohPtyStdinMode::RawTty {
        return join_zenoh_pty_stdin_thread(input_thread);
    }

    join_finished_zenoh_pty_stdin_thread(input_thread)
}

fn join_finished_zenoh_pty_stdin_thread(
    input_thread: &mut Option<thread::JoinHandle<io::Result<()>>>,
) -> io::Result<()> {
    if input_thread
        .as_ref()
        .is_some_and(|handle| handle.is_finished())
    {
        return join_zenoh_pty_stdin_thread(input_thread);
    }

    Ok(())
}

fn join_zenoh_pty_stdin_thread(
    input_thread: &mut Option<thread::JoinHandle<io::Result<()>>>,
) -> io::Result<()> {
    let Some(handle) = input_thread.take() else {
        return Ok(());
    };
    match handle.join() {
        Ok(result) => result,
        Err(_) => Err(io::Error::other("Zenoh PTY stdin thread panicked")),
    }
}

pub(super) fn run_client_pty_over_session_bridge_tty(
    session_bridge: &mut ZenohClientSessionBridge,
    open_line: String,
    fail_on_nonzero_exit: bool,
) -> io::Result<()> {
    let ready = wait_for_pty_ready_over_session_bridge(session_bridge, open_line)?;
    let _raw_guard = crate::pty_control::LocalRawTerminalGuard::enter_if_tty()?;
    run_client_pty_over_session_bridge_threaded_stdin(
        &mut session_bridge.subscriber,
        session_bridge.session.clone(),
        session_bridge.to_daemon_key.clone(),
        ready,
        fail_on_nonzero_exit,
        ZenohPtyStdinMode::RawTty,
    )
}

pub(super) fn run_client_pty_over_session_bridge_owned(
    mut session_bridge: ZenohClientSessionBridge,
    open_line: String,
    fail_on_nonzero_exit: bool,
) -> io::Result<()> {
    let ready = wait_for_pty_ready_over_session_bridge(&mut session_bridge, open_line)?;
    let session_id = session_bridge.session_id.clone();
    let raw_guard = if std::io::stdin().is_terminal() {
        crate::pty_control::LocalRawTerminalGuard::enter_if_tty()?
    } else {
        None
    };
    let stdin_mode = if raw_guard.is_some() {
        ZenohPtyStdinMode::RawTty
    } else {
        ZenohPtyStdinMode::Pipe
    };
    let result = {
        let _raw_guard = raw_guard;
        run_client_pty_over_session_bridge_threaded_stdin(
            &mut session_bridge.subscriber,
            session_bridge.session.clone(),
            session_bridge.to_daemon_key.clone(),
            ready,
            fail_on_nonzero_exit,
            stdin_mode,
        )
    };
    let close_result = session_bridge
        .publisher
        .put(render_session_close_payload(&session_id))
        .wait()
        .map_err(to_io_error);

    match (result, close_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), _) => Err(err),
        (Ok(()), Err(err)) => Err(err),
    }
}

pub(super) fn run_client_pty_attach_over_session_bridge_owned(
    mut session_bridge: ZenohClientSessionBridge,
    attach_line: String,
    fail_on_nonzero_exit: bool,
) -> io::Result<()> {
    let attached = wait_for_pty_attached_over_session_bridge(&mut session_bridge, attach_line)?;
    let ready = PtyReadyFrame {
        session_id: attached.session_id,
        cols: attached.cols,
        rows: attached.rows,
    };
    let session_id = session_bridge.session_id.clone();
    let raw_guard = if std::io::stdin().is_terminal() {
        crate::pty_control::LocalRawTerminalGuard::enter_if_tty()?
    } else {
        None
    };
    let stdin_mode = if raw_guard.is_some() {
        ZenohPtyStdinMode::RawTty
    } else {
        ZenohPtyStdinMode::Pipe
    };
    let result = {
        let _raw_guard = raw_guard;
        run_client_pty_over_session_bridge_threaded_stdin(
            &mut session_bridge.subscriber,
            session_bridge.session.clone(),
            session_bridge.to_daemon_key.clone(),
            ready,
            fail_on_nonzero_exit,
            stdin_mode,
        )
    };
    let close_result = session_bridge
        .publisher
        .put(render_session_close_payload(&session_id))
        .wait()
        .map_err(to_io_error);

    match (result, close_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), _) => Err(err),
        (Ok(()), Err(err)) => Err(err),
    }
}

/// 让 daemon 确认 session channel 已就绪, 失败按**同 session_id 重试一次**处理 (RAI-564)。
///
/// 单行路径 (`execute_remote_request_with_retry_on_timeout`) 对超时本来就重试一次,
/// 一次性多行路径原先只试一次就把整条命令判死。重试用**同一个 session_id**: daemon 那边
/// 若已经登记过这个 id, 第二次 query 会立刻应答, 也就同时盖住「ack 丢失」与「ack 迟到」两种形态;
/// 换新 id 重开则只会在 daemon 上再留一个 bridge。
fn ensure_daemon_session_bridge_open(
    session: &zenoh::Session,
    control_key: &str,
    session_id: &str,
    timeout: Duration,
) -> io::Result<()> {
    match try_ensure_daemon_session_bridge_open(session, control_key, session_id, timeout) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::TimedOut => {
            log::warn!(
                "zenoh session open 未拿到 ack, 同 session_id 重试一次: session_id={session_id}, cause={err}"
            );
            try_ensure_daemon_session_bridge_open(session, control_key, session_id, timeout)
        }
        Err(err) => Err(err),
    }
}

fn try_ensure_daemon_session_bridge_open(
    session: &zenoh::Session,
    control_key: &str,
    session_id: &str,
    timeout: Duration,
) -> io::Result<()> {
    let replies = session
        .get(control_key)
        .payload(render_session_open_payload(session_id))
        .timeout(timeout)
        .wait()
        .map_err(to_io_error)?;

    while let Ok(reply) = replies.recv() {
        if reply.result().is_ok() {
            return Ok(());
        }
    }

    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("Zenoh session open 超时,未收到 control_key={control_key} 的 ack"),
    ))
}

pub(super) fn execute_remote_request(
    session: &zenoh::Session,
    control_key: &str,
    line: &str,
    timeout: Duration,
    session_bridge: &mut ZenohClientSessionBridge,
) -> io::Result<String> {
    ensure_daemon_session_bridge_open(session, control_key, &session_bridge.session_id, timeout)?;

    session_bridge
        .publisher
        .put(line.to_owned())
        .wait()
        .map_err(to_io_error)?;

    let mut frames = Vec::new();
    let response_deadline = Instant::now() + LINE_CONTROL_RESPONSE_TIMEOUT.max(timeout);
    loop {
        let now = Instant::now();
        if now >= response_deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "Zenoh session bridge 在 {}ms 内未收到 final @response",
                    LINE_CONTROL_RESPONSE_TIMEOUT.max(timeout).as_millis()
                ),
            ));
        }

        // ------------------------------------------------------------
        // `recv_timeout()` 返回 `Ok(None)` 表示这轮等待超时。
        // 它不是 subscriber closed,所以这里继续等待直到明确 deadline。
        // 这样慢一点的 GUI side-effect,例如 `@window-activate`,
        // 不会被误报为 “subscriber 在收到结果前关闭”。
        // ------------------------------------------------------------
        let recv_timeout = timeout.min(response_deadline.saturating_duration_since(now));
        let sample = session_bridge
            .subscriber
            .recv_timeout(recv_timeout)
            .map_err(|err| io::Error::new(io::ErrorKind::TimedOut, err.to_string()))?;
        let Some(sample) = sample else {
            continue;
        };
        let payload = sample.payload().try_to_string().map_err(to_io_error)?;
        frames.push(payload.to_string());

        if payload.starts_with("@response ") {
            return Ok(frames.join("\n"));
        }
    }
}

fn zenoh_pty_subscriber_closed_before_terminal(
    err: impl std::fmt::Display,
    session_id: &str,
) -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        format!(
            "Zenoh PTY subscriber 在收到 terminal lifecycle frame 前关闭: session_id={session_id}, error={err}"
        ),
    )
}

fn to_io_error(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}
