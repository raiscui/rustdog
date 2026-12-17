use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use std::{
    collections::HashSet,
    io,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use zenoh::Wait;

use super::session_payload::parse_session_close_payload;
use crate::{
    control_actions::SystemControlActionExecutor,
    control_core::{parse_and_execute_control_line, render_protocol_error_response},
    control_frames::ControlFrame,
    control_session::ControlPeerSession,
    zenoh_identity::{
        build_session_to_control_key_with_root, build_session_to_daemon_key_with_root,
    },
};

/// 打开 daemon 侧 session bridge。
///
/// 这里负责把 `to-daemon` 的文本 frame 翻译为 PTY lifecycle 或普通 control outcome,
/// 并把结果统一发回 `to-control`。
/// 存活的 bridge 线程数 (RAI-1050)。**不依赖线程名/comm** —— 命名没落到 comm 上时,
/// 一切「按名字数线程」的观测面都会看不见对象, 于是「0 条」既可能真退了也可能压根没数到。
static ALIVE_BRIDGE_THREADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn alive_bridge_threads() -> usize {
    ALIVE_BRIDGE_THREADS.load(std::sync::atomic::Ordering::SeqCst)
}

pub(super) fn open_daemon_session_bridge(
    session: &zenoh::Session,
    keyexpr_root: &str,
    namespace: &str,
    session_id: &str,
    shell: &str,
    executor: SystemControlActionExecutor,
    active_session_bridges: Arc<Mutex<HashSet<String>>>,
) -> io::Result<()> {
    let to_daemon_key = build_session_to_daemon_key_with_root(keyexpr_root, namespace, session_id);
    let to_control_key =
        build_session_to_control_key_with_root(keyexpr_root, namespace, session_id);
    let subscriber = session
        .declare_subscriber(to_daemon_key)
        .with(crate::control_diagnostics::channel(
            |sample: &zenoh::sample::Sample| {
                sample.payload().try_to_string().map_or(true, |line| {
                    !matches!(
                        crate::control_frames::PtyStdinFrame::parse_wire_message(&line),
                        Ok(Some(_))
                    )
                })
            },
        ))
        .wait()
        .map_err(to_io_error)?;
    let publisher = Arc::new(Mutex::new(
        session
            .declare_publisher(to_control_key)
            .wait()
            .map_err(to_io_error)?,
    ));
    let shell = shell.to_owned();
    let session_id = session_id.to_owned();

    // 名字化 (RAI-1050): 让「哪一类线程没回收」能用 /proc/<pid>/task/*/comm 分开数,
    // 而不是靠日志猜。名字里带 session_id, 与其他 transport 线程区分得开。
    let bridge_thread_name = format!("rdog-bridge-{session_id}");
    let bridge_thread = thread::Builder::new()
        .name(bridge_thread_name)
        .spawn(move || {
        ALIVE_BRIDGE_THREADS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        log::info!(
            "zenoh session bridge thread start: session_id={session_id}, alive={}, tid={:?}",
            alive_bridge_threads(),
            std::thread::current().id()
        );
        let session_idle_timeout = Duration::from_secs(60);
        let session_active_poll = Duration::from_millis(25);
        let mut active_pty_session = None::<crate::pty_control::AttachedPtySession>;

        loop {
            if let Some(session) = active_pty_session.as_mut() {
                log::debug!(
                    "Zenoh PTY bridge polling session: bridge_session_id={}, pty_session_id={}",
                    session_id,
                    session.session_id()
                );
                let mut saw_frame = false;
                let mut should_clear_active_session = false;
                for _ in 0..32 {
                    let Ok(frame) = session.try_recv_frame() else {
                        break;
                    };
                    saw_frame = true;
                    let (frame_kind, payload_len) = describe_pty_bridge_frame(&frame);
                    log::debug!(
                        "Zenoh PTY bridge forwarding frame: bridge_session_id={}, pty_session_id={}, frame_kind={}, payload_bytes={}",
                        session_id,
                        session.session_id(),
                        frame_kind,
                        payload_len
                    );
                    let wire_message = frame.to_wire_message();
                    let _ = publish_zenoh_text(&publisher, &wire_message);
                    if ControlPeerSession::lifecycle_decision_for_frame(&frame)
                        .should_stop_streaming()
                    {
                        should_clear_active_session = true;
                        break;
                    }
                }
                if !saw_frame {
                    log::debug!(
                        "Zenoh PTY bridge had no queued frame: bridge_session_id={}, pty_session_id={}",
                        session_id,
                        session.session_id()
                    );
                }
                if should_clear_active_session {
                    active_pty_session = None;
                }
            }

            // Task/Spawn Phase 2 (spec §6.4): 绑定本 session 且仍有 running 任务
            // (或帧待 drain) 时加快到 25ms, 对齐 PTY active 节奏; 否则维持 idle。
            let has_live_task = crate::task_control::session_has_live_tasks(session_id.as_str());
            let recv_timeout = if active_pty_session.is_some() || has_live_task {
                session_active_poll
            } else {
                session_idle_timeout
            };

            // drain 绑定本 session 的 task 进度帧并转发到 to-control (at-most-once)。
            // INFO 级日志是 e2e 的 daemon 侧证据: client 在 one-shot 模式下可能
            // 先于终态帧退出 (行间隙毫秒级竞态), 帧发布本身以日志为准。
            for frame in crate::task_control::drain_session_frames(session_id.as_str()) {
                let wire_message = frame.to_wire_message();
                log::info!(
                    "task frame pushed to session channel: bridge_session_id={}, frame={wire_message}",
                    session_id
                );
                let _ = publish_zenoh_text(&publisher, &wire_message);
            }

            match subscriber.recv_timeout(recv_timeout) {
                Ok(Some(sample)) => {
                    let sample = sample.dequeue();
                    let Ok(line) = sample.payload().try_to_string().map_err(to_io_error) else {
                        continue;
                    };
                    log::debug!(
                        "Zenoh session bridge received inbound line: bridge_session_id={}, active_pty={}, bytes={}",
                        session_id,
                        active_pty_session
                            .as_ref()
                            .map(|session| session.session_id())
                            .unwrap_or("<none>"),
                        line.len()
                    );
                    if let Ok(Some(close_session_id)) = parse_session_close_payload(line.as_ref()) {
                        if close_session_id == session_id {
                            if let Ok(mut bridges) = active_session_bridges.lock() {
                                bridges.remove(&session_id);
                            }
                            log::info!(
                                "zenoh session bridge closed: session_id={session_id}, alive={}, tid={:?}",
                                alive_bridge_threads(),
                                std::thread::current().id()
                            );
                            let _ = publish_zenoh_text(&publisher, "@response 0");
                            let alive =
                                ALIVE_BRIDGE_THREADS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) - 1;
                            log::info!(
                                "zenoh session bridge thread exit: session_id={session_id}, alive={alive}, tid={:?}",
                                std::thread::current().id()
                            );
                            return;
                        }
                    }
                    if matches!(parse_session_close_payload(line.as_ref()), Ok(Some(_))) {
                        break;
                    }
                    if let Some(session) = active_pty_session.as_ref() {
                        match crate::control_frames::PtyStdinFrame::parse_wire_message(
                            line.as_ref(),
                        ) {
                            Ok(Some(frame)) => {
                                if frame.session_id == session.session_id() {
                                    match BASE64_STANDARD.decode(frame.data.as_bytes()) {
                                        Ok(bytes) => {
                                            log::debug!(
                                                "Zenoh PTY bridge forwarding stdin frame: bridge_session_id={}, pty_session_id={}, bytes={}",
                                                session_id,
                                                session.session_id(),
                                                bytes.len()
                                            );
                                            let _ = session.send_stdin_bytes(bytes);
                                        }
                                        Err(err) => {
                                            let response = render_protocol_error_response(
                                                None,
                                                64,
                                                &format!("@pty-stdin base64 数据无法解码: {err}"),
                                            );
                                            let _ = publish_zenoh_text(&publisher, &response);
                                        }
                                    }
                                    continue;
                                }

                                let response = render_protocol_error_response(
                                    None,
                                    64,
                                    "PTY stdin frame 的 session_id 与当前 attached PTY 不匹配",
                                );
                                let _ = publish_zenoh_text(&publisher, &response);
                                continue;
                            }
                            Ok(None) => {}
                            Err(err) => {
                                let response =
                                    render_protocol_error_response(None, 64, &err.to_string());
                                let _ = publish_zenoh_text(&publisher, &response);
                                continue;
                            }
                        }

                        match crate::control_frames::PtyResizeFrame::parse_wire_message(
                            line.as_ref(),
                        ) {
                            Ok(Some(frame)) => {
                                if frame.session_id == session.session_id() {
                                    log::debug!(
                                        "Zenoh PTY bridge forwarding resize frame: bridge_session_id={}, pty_session_id={}, cols={}, rows={}",
                                        session_id,
                                        session.session_id(),
                                        frame.cols,
                                        frame.rows
                                    );
                                    let _ = session.resize(frame.cols, frame.rows);
                                    continue;
                                }

                                let response = render_protocol_error_response(
                                    None,
                                    64,
                                    "PTY resize frame 的 session_id 与当前 attached PTY 不匹配",
                                );
                                let _ = publish_zenoh_text(&publisher, &response);
                                continue;
                            }
                            Ok(None) => {}
                            Err(err) => {
                                let response =
                                    render_protocol_error_response(None, 64, &err.to_string());
                                let _ = publish_zenoh_text(&publisher, &response);
                                continue;
                            }
                        }

                        match crate::pty_control::should_close_pty_session(
                            line.as_ref(),
                            session.session_id(),
                        ) {
                            Ok(true) => {
                                let _ = session.close("force_close");
                                continue;
                            }
                            Ok(false) => {}
                            Err(err) => {
                                let response =
                                    render_protocol_error_response(None, 64, &err.to_string());
                                let _ = publish_zenoh_text(&publisher, &response);
                                continue;
                            }
                        }
                        if matches!(
                            crate::control_protocol::parse_control_line(line.as_ref()),
                            Ok(crate::control_protocol::ControlParseResult::Control(
                                crate::control_protocol::ControlRequest {
                                    command: crate::control_protocol::ControlCommand::PtyDetach(_),
                                    ..
                                }
                            ))
                        ) {
                            let _ = session.detach("owner_detach");
                            continue;
                        }

                        let mut bytes = line.as_bytes().to_vec();
                        bytes.push(b'\n');
                        let _ = session.send_stdin_bytes(bytes);
                        continue;
                    }
                    match crate::pty_control::parse_pty_open_request(line.as_ref()) {
                        Ok(Some(request)) => {
                            log::info!(
                                "Zenoh PTY open received on session bridge: bridge_session_id={}",
                                session_id
                            );
                            match crate::pty_control::open_attached_pty_session(request) {
                                Ok(session) => {
                                    log::info!(
                                        "Zenoh PTY session attached to bridge: bridge_session_id={}, pty_session_id={}",
                                        session_id,
                                        session.session_id()
                                    );
                                    active_pty_session = Some(session)
                                }
                                Err(err) => {
                                    log::warn!(
                                        "Zenoh PTY open failed on session bridge: bridge_session_id={}, error={}",
                                        session_id,
                                        err
                                    );
                                    let response =
                                        render_protocol_error_response(None, 70, &err.to_string());
                                    let _ = publish_zenoh_text(&publisher, &response);
                                }
                            }
                            continue;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let response =
                                render_protocol_error_response(None, 64, &err.to_string());
                            let _ = publish_zenoh_text(&publisher, &response);
                            continue;
                        }
                    }

                    match crate::pty_control::parse_pty_attach_request(line.as_ref()) {
                        Ok(Some(request)) => {
                            match crate::pty_control::attach_active_pty_session(request) {
                                Ok(Some(session)) => active_pty_session = Some(session),
                                Ok(None) => {
                                    let response = render_protocol_error_response(
                                        None,
                                        64,
                                        "PTY attach 目标 session 不存在",
                                    );
                                    let _ = publish_zenoh_text(&publisher, &response);
                                }
                                Err(err) => {
                                    let response =
                                        render_protocol_error_response(None, 70, &err.to_string());
                                    let _ = publish_zenoh_text(&publisher, &response);
                                }
                            }
                            continue;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let response =
                                render_protocol_error_response(None, 64, &err.to_string());
                            let _ = publish_zenoh_text(&publisher, &response);
                            continue;
                        }
                    }

                    // 端口转发 (specs/rdog-port-forward-plan.md): 这条 session bridge 被
                    // `@forward` 认领后, 转发数据与生命周期帧都在 run_forward_session 里处理,
                    // 直到客户端 `@forward-close` / TTL 到期 / 会话断。
                    match crate::control_forward::parse_forward_open_request(line.as_ref()) {
                        Ok(Some((request_id, request))) => {
                            let sink_publisher = Arc::clone(&publisher);
                            let sink: crate::control_forward::daemon::FrameSink =
                                Arc::new(move |frame: &ControlFrame| {
                                    publish_zenoh_text(&sink_publisher, &frame.to_wire_message())
                                });
                            let result = crate::control_forward::daemon::run_forward_session(
                                request,
                                &crate::control_forward::policy(),
                                crate::control_forward::active_sessions(),
                                Arc::clone(&sink),
                                || match subscriber.recv_timeout(Duration::from_millis(250)) {
                                    Ok(Some(sample)) => {
                                        let sample = sample.dequeue();
                                        match sample.payload().try_to_string() {
                                            Ok(payload) => Ok(Some(payload.to_string())),
                                            Err(err) => {
                                                log::debug!(
                                                    "forward: zenoh 入站 payload 不是字符串: {err}"
                                                );
                                                Ok(Some(String::new()))
                                            }
                                        }
                                    }
                                    // FIFO 的 Ok(None) 是一次等待超时, 不是 channel 关闭。
                                    Ok(None) => Ok(Some(String::new())),
                                    Err(_) => Ok(None),
                                },
                                |inbound| {
                                    crate::control_forward::daemon::reply_for_non_forward_line(
                                        inbound, &shell, &executor,
                                    )
                                },
                            );
                            if let Err(err) = result {
                                let response =
                                    crate::control_forward::render_open_error(request_id, &err);
                                let _ = publish_zenoh_text(&publisher, &response);
                            }
                            continue;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let response =
                                render_protocol_error_response(None, 64, &err.to_string());
                            let _ = publish_zenoh_text(&publisher, &response);
                            continue;
                        }
                    }

                    // Phase F-3 (ticket 03 fix): session bridge dispatcher 必须跟 executor 共享
                    // 同一 CancelRegistry, 否则 `@cancel#seq` signal 找不到 in-flight seq。
                    // 跟 zenoh_control.rs:240 一样的修法, 这是 ticket 03 跨实例 bug 的第二个 instance。
                    let outcome = parse_and_execute_control_line(
                        line.as_ref(),
                        &shell,
                        &executor,
                        executor.cancel_registry(),
                    );
                    let session_core = ControlPeerSession::new(session_id.as_str());
                    let dispatch_result = publisher
                        .lock()
                        .map_err(|_| io::Error::other("Zenoh publisher lock poisoned"))
                        .and_then(|mut publisher| {
                            session_core.dispatch_outcome_ref(&outcome, &mut *publisher)
                        });
                    // Task/Spawn Phase 2 (spec §6.4): spawn 请求的推送 lane 跟随来路。
                    // 用请求行前缀识别 (比逐条解析响应更省), bind 后下一轮 drain
                    // 会把 started 帧一并带给本 session。
                    if line.trim_start().starts_with("@spawn") {
                        for frame in &outcome.outbound_frames {
                            if let ControlFrame::ResponseLine(response) = frame {
                                crate::task_control::bind_task_lane_from_spawn_response(
                                    response,
                                    session_id.as_str(),
                                );
                            }
                        }
                    }
                    if let Err(err) = dispatch_result {
                        log::warn!(
                            "Zenoh session bridge failed to dispatch outcome: bridge_session_id={}, error={}",
                            session_id,
                            err
                        );
                    }
                }
                // 有活跃 PTY 或活跃 task 绑定时, recv_timeout 被压到 25ms,
                // 超时 (Ok(None)/Err) 是节奏超时不是 session 关闭, 必须 continue;
                // 否则 task 运行期间首个 25ms 超时就会误关 bridge, 终态帧永远发不出
                Ok(None) if active_pty_session.is_some() || has_live_task => continue,
                Ok(None) => break,
                Err(_) if active_pty_session.is_some() || has_live_task => continue,
                Err(_) => break,
            }
        }

        if let Ok(mut bridges) = active_session_bridges.lock() {
            bridges.remove(&session_id);
        }
    });
    // 线程起不来 (EAGAIN 等) 必须回给调用方, 由它把 session_id 从登记表撤掉;
    // 静默丢弃会留下「已登记、无 bridge」的会话 (RAI-1050 评审 medium)。
    bridge_thread.map_err(to_io_error)?;

    Ok(())
}

fn publish_zenoh_text(
    publisher: &Arc<Mutex<zenoh::pubsub::Publisher<'static>>>,
    payload: &str,
) -> io::Result<()> {
    let publisher = publisher
        .lock()
        .map_err(|_| io::Error::other("Zenoh publisher lock poisoned"))?;
    publisher.put(payload).wait().map_err(to_io_error)
}

fn describe_pty_bridge_frame(frame: &ControlFrame) -> (&'static str, usize) {
    match frame {
        ControlFrame::PtyReady(_) => ("pty-ready", 0),
        ControlFrame::PtyOutput(frame) => ("pty-output", frame.data.len()),
        ControlFrame::PtyExit(_) => ("pty-exit", 0),
        ControlFrame::PtyClosed(_) => ("pty-closed", 0),
        ControlFrame::PtyDetached(_) => ("pty-detached", 0),
        ControlFrame::PtyAttached(_) => ("pty-attached", 0),
        ControlFrame::ForwardConnect(_) => ("forward-connect", 0),
        ControlFrame::ForwardReady(_) => ("forward-ready", 0),
        ControlFrame::ForwardConnected(_) => ("forward-connected", 0),
        ControlFrame::ForwardConnectFailed(_) => ("forward-connect-failed", 0),
        ControlFrame::ForwardData(frame) => ("forward-data", frame.data.len()),
        ControlFrame::ForwardCredit(_) => ("forward-credit", 0),
        ControlFrame::ForwardEof(_) => ("forward-eof", 0),
        ControlFrame::ForwardStreamClosed(_) => ("forward-stream-closed", 0),
        ControlFrame::ForwardClosed(_) => ("forward-closed", 0),
        ControlFrame::ResponseLine(line) => ("response-line", line.len()),
        ControlFrame::SaveFile(frame) => ("savefile", frame.data.len()),
        ControlFrame::TaskStarted(_) => ("task-started", 0),
        ControlFrame::TaskProgress(frame) => ("task-progress", frame.step.len()),
        ControlFrame::TaskCompleted(_) => ("task-completed", 0),
        ControlFrame::TaskFailed(_) => ("task-failed", 0),
    }
}

fn to_io_error(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}
