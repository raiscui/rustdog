//! 客户端侧: 本机监听、多路复用、状态快照。
//!
//! 监听必须在客户端进程里 (daemon 到不了本机回环), 所以「会话断 → 本地监听立即关」
//! 是进程语义而不是清理约定: 进程没了, socket 就没了。

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs, io,
    io::{Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use crate::control_frames::{
    ControlFrame, ForwardClosedFrame, ForwardConnectFailedFrame, ForwardConnectFrame,
    ForwardCreditFrame, ForwardDataFrame, ForwardEofFrame, ForwardReadyFrame,
    ForwardStreamClosedFrame,
};
use crate::control_protocol::ForwardOpenRequest;

use super::{
    stream::{Stream, StreamCommand, MAX_WINDOW_CHUNKS},
    ForwardEndpoint, ERROR_LOCAL_LISTEN_FAILED, ERROR_LOCAL_PORT_IN_USE, FORWARD_CHUNK_BYTES,
    FORWARD_STREAM_QUEUE_CHUNKS, READY_TIMEOUT,
};

mod group;
pub(crate) use group::{ForwardGroup, GroupMember};

pub(crate) const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(500);

/// 一次 forward 客户端运行的输入。
pub(crate) struct ForwardClientOptions {
    /// 人读的目标标签 (回执与状态文件里用)。
    pub(crate) target_label: String,
    /// 本机监听地址 (`127.0.0.1:<port>` / `0.0.0.0:<port>`)。
    pub(crate) listen: SocketAddr,
    pub(crate) remote: ForwardEndpoint,
    pub(crate) ttl: Duration,
    pub(crate) allow_non_loopback_dial: bool,
    /// `--json`: 回执与 `--list` 用 JSON 输出。
    pub(crate) json: bool,
    pub(crate) group: Option<GroupMember>,
}

/// 会话 IO 抽象: 让 TCP / WebSocket / Zenoh 三条链路共用同一份多路复用逻辑。
pub(crate) struct ForwardClientIo {
    /// 写一条会话帧。
    pub(crate) write: Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync>,
    /// 阻塞读一条会话帧; `Ok(None)` = 会话结束。只在读线程里调用。
    pub(crate) read: Box<dyn FnMut() -> io::Result<Option<String>> + Send>,
    /// 会话收尾 (Zenoh 需要显式 `@session-close`; TCP 直接关连接)。
    pub(crate) close: Box<dyn FnMut() -> io::Result<()> + Send>,
}

/// 运行结束的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ForwardRunEnd {
    /// 客户端主动结束 (`--close` / SIGINT / TTL)。
    Requested { reason: &'static str },
    /// daemon 结束会话 (`@forward-closed`)。
    RemoteClosed { reason: String },
    /// 控制会话断链 (daemon 退出 / 网络断)。
    ControlLost,
}

impl ForwardRunEnd {
    pub(crate) fn is_error(&self) -> bool {
        matches!(self, Self::ControlLost)
    }

    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Requested { reason } => format!("closed by client: {reason}"),
            Self::RemoteClosed { reason } => format!("closed by daemon: {reason}"),
            Self::ControlLost => "control session ended".to_owned(),
        }
    }
}

enum OutboundFrame {
    Control(ControlFrame),
    Data { stream_id: u32, bytes: Vec<u8> },
}

struct ForwardCounters {
    bytes_up: AtomicU64,
    bytes_down: AtomicU64,
    streams_total: AtomicU64,
    streams_open: AtomicU64,
    /// 因并发流上限被拒的本地连接数 (`--list` 要能看出来)。
    rejected: AtomicU64,
}

type StreamMap = Arc<Mutex<HashMap<u32, Arc<Stream>>>>;

/// 跑一条 forward 直到结束。
pub(crate) fn run_forward_client(
    io: ForwardClientIo,
    mut options: ForwardClientOptions,
) -> io::Result<ForwardRunEnd> {
    let ForwardClientIo {
        write,
        mut read,
        mut close,
    } = io;
    let (listener, group) = match options.group.take() {
        Some(GroupMember {
            listener,
            group,
            index,
        }) => (Ok(listener), Some((group, index))),
        None => (bind_listener(options.listen), None),
    };
    let (listener, bound) = match listener.and_then(|listener| {
        listener.set_nonblocking(true)?;
        let bound = listener.local_addr()?;
        Ok((listener, bound))
    }) {
        Ok(listener) => listener,
        Err(err) => {
            let _ = close();
            return Err(err);
        }
    };
    let exposed = !bound.ip().is_loopback();

    let request = ForwardOpenRequest {
        remote: options.remote.display(),
        listen: Some(bound.to_string()),
        ttl_ms: Some(options.ttl.as_millis() as u64),
        allow_non_loopback_dial: options.allow_non_loopback_dial,
        require_daemon_instance: group.is_some(),
    };
    let open_line = render_forward_open_line(&request);

    // 建立失败必须先收掉会话 (Zenoh 上是显式 `@session-close`, 否则 daemon 侧
    // 的 bridge 线程与 subscriber 会挂到重启为止)。
    let OpenedForward {
        mut ready,
        window,
        admitted_at,
    } = match open_forward_session(
        &write,
        read.as_mut(),
        &open_line,
        group.as_ref().map(|(group, _)| group.as_ref()),
    ) {
        Ok(ready) => ready,
        Err(err) => {
            let _ = close();
            return Err(err);
        }
    };

    let forward_id = ready.forward_id.clone();
    let created_at = super::now_rfc3339();

    let stop_flag = Arc::new(AtomicBool::new(false));
    let control_lost = Arc::new(AtomicBool::new(false));
    let remote_closed = Arc::new(Mutex::new(None::<String>));
    let counters = Arc::new(ForwardCounters {
        bytes_up: AtomicU64::new(0),
        bytes_down: AtomicU64::new(0),
        streams_total: AtomicU64::new(0),
        streams_open: AtomicU64::new(0),
        rejected: AtomicU64::new(0),
    });
    let streams: StreamMap = Arc::new(Mutex::new(HashMap::new()));
    let interrupt = Arc::new(AtomicBool::new(false));
    if group.is_none() {
        if let Err(err) = crate::daemon::install_shutdown_handlers(Arc::clone(&interrupt)) {
            let _ = close();
            return Err(err);
        }
    }

    // 单线程写者: 所有帧 (状态 + 数据) 从这一个队列出去, 保证帧不交错。
    let (frame_tx, frame_rx) = sync_channel(FORWARD_STREAM_QUEUE_CHUNKS * 8);
    let writer = {
        let write = Arc::clone(&write);
        let stop_flag = Arc::clone(&stop_flag);
        let control_lost = Arc::clone(&control_lost);
        let counters = Arc::clone(&counters);
        let forward_id = forward_id.clone();
        thread::Builder::new()
            .name("rdog-forward-writer".to_owned())
            .spawn(move || {
                if drain_frames(write, frame_rx, &stop_flag, &counters, &forward_id).is_err()
                    && !stop_flag.load(Ordering::SeqCst)
                {
                    control_lost.store(true, Ordering::SeqCst);
                }
            })
    };
    let writer = match writer {
        Ok(writer) => writer,
        Err(err) => {
            let _ = close();
            return Err(err);
        }
    };

    let reader = {
        let streams = Arc::clone(&streams);
        let counters = Arc::clone(&counters);
        let control_lost = Arc::clone(&control_lost);
        let remote_closed = Arc::clone(&remote_closed);
        let stop_flag = Arc::clone(&stop_flag);
        let forward_id = forward_id.clone();
        let read: Box<dyn FnMut() -> io::Result<Option<String>> + Send> = read;
        thread::Builder::new()
            .name("rdog-forward-reader".to_owned())
            .spawn(move || {
                dispatch_frames(
                    read,
                    &forward_id,
                    &streams,
                    &counters,
                    &control_lost,
                    &remote_closed,
                    &stop_flag,
                    window,
                )
            })
    };
    let reader = match reader {
        Ok(reader) => reader,
        Err(err) => {
            let _ = close();
            drop(frame_tx);
            let _ = writer.join();
            return Err(err);
        }
    };

    let deadline = if group.is_some() {
        admitted_at + options.ttl.min(Duration::from_millis(ready.ttl_ms))
    } else {
        Instant::now() + options.ttl
    };
    if group.is_some() {
        ready.listen = bound.to_string();
    }
    let snapshot = SnapshotSource {
        counters: Arc::clone(&counters),
        row: ForwardSnapshot {
            id: forward_id.clone(),
            group_id: group.as_ref().map(|(group, _)| group.id.clone()),
            pid: std::process::id(),
            target: options.target_label.clone(),
            listen: bound.to_string(),
            remote: options.remote.display(),
            status: "listening".to_owned(),
            exposed,
            dial_policy: ready.dial_policy.clone(),
            bytes_up: 0,
            bytes_down: 0,
            streams_open: 0,
            streams_total: 0,
            rejected: 0,
            created_at,
            sampled_at_unix_ms: 0,
        },
    };
    let single_snapshot = match &group {
        Some((group, index)) => {
            group.ready(
                *index,
                group::PendingMember {
                    deadline,
                    ready,
                    snapshot,
                    control_lost: Arc::clone(&control_lost),
                    remote_closed: Arc::clone(&remote_closed),
                },
            );
            None
        }
        None => {
            let path = state_file_path(&forward_id);
            print_receipt(&ready, &options, bound, exposed);
            let _ = write_snapshot(&path, &snapshot.sample(unix_now_ms()));
            Some((path, stop_marker_path(&forward_id), snapshot))
        }
    };
    let mut next_sample = Instant::now() + SNAPSHOT_INTERVAL;
    let end: ForwardRunEnd;

    loop {
        if control_lost.load(Ordering::SeqCst) {
            end = ForwardRunEnd::ControlLost;
            break;
        }
        if let Some(reason) = remote_closed.lock().ok().and_then(|value| value.clone()) {
            end = ForwardRunEnd::RemoteClosed { reason };
            break;
        }
        if stop_flag.load(Ordering::SeqCst)
            || interrupt.load(Ordering::SeqCst)
            || group.as_ref().is_some_and(|(group, _)| group.is_stopping())
            || single_snapshot
                .as_ref()
                .is_some_and(|(_, stop, _)| stop.exists())
        {
            end = ForwardRunEnd::Requested {
                reason: "client_close",
            };
            break;
        }
        if Instant::now() >= deadline {
            end = ForwardRunEnd::Requested {
                reason: "ttl_expired",
            };
            break;
        }
        if group.as_ref().is_some_and(|(group, _)| !group.is_running()) {
            thread::sleep(Duration::from_millis(20));
            continue;
        }

        match listener.accept() {
            Ok((socket, peer)) => {
                accept_stream(
                    socket,
                    peer,
                    &forward_id,
                    &streams,
                    &frame_tx,
                    &counters,
                    window,
                );
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                log::warn!("forward accept 失败: {err}");
                thread::sleep(Duration::from_millis(20));
            }
        }

        if let Some((path, _, snapshot)) = &single_snapshot {
            if Instant::now() >= next_sample {
                next_sample = Instant::now() + SNAPSHOT_INTERVAL;
                let _ = write_snapshot(path, &snapshot.sample(unix_now_ms()));
            }
        }
    }

    if let Some((group, _)) = group.as_ref() {
        group.member_ended(bound, end.clone());
    }

    log::info!(
        "forward 客户端收尾: forward_id={forward_id}, end={}, bytes_up={}, bytes_down={}",
        end.describe(),
        counters.bytes_up.load(Ordering::SeqCst),
        counters.bytes_down.load(Ordering::SeqCst)
    );

    // 收尾顺序是有语义的, 而且总时长必须有界 (SIGINT / --close / TTL 都不许挂住):
    // 1. 先关本地监听 —— 「会话断 → 监听立即关」的可见判据, 不等任何阻塞写;
    // 2. 再断所有流 (try_send, 不阻塞);
    // 3. 最后尽力 (带 500ms 上限) 通知 daemon 结束会话, 超时就关传输。
    stop_flag.store(true, Ordering::SeqCst);
    drop(listener);
    shutdown_all_streams(&streams);
    if group.is_none() {
        remove_member_snapshot(&forward_id);
    }

    let close_line = format!("@forward-close:{{\"forward_id\":\"{forward_id}\"}}");
    let close_writer = Arc::clone(&write);
    let close_thread = thread::Builder::new()
        .name("rdog-forward-close".to_owned())
        .spawn(move || {
            let _ = close_writer(&close_line);
        });
    let wait_until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < wait_until {
        if remote_closed
            .lock()
            .map(|value| value.is_some())
            .unwrap_or(false)
            || control_lost.load(Ordering::SeqCst)
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    // 关传输会叫醒可能还卡在阻塞写上的收尾线程。
    let _ = close();
    if let Ok(handle) = close_thread {
        let _ = handle.join();
    }
    // 写队列的最后一个发送端在这里, 不 drop 就 join 不完写线程。
    drop(frame_tx);
    let _ = writer.join();
    let _ = reader.join();

    Ok(end)
}

pub(crate) fn bind_listener(listen: SocketAddr) -> io::Result<TcpListener> {
    TcpListener::bind(listen).map_err(|err| {
        let code = if err.kind() == io::ErrorKind::AddrInUse {
            ERROR_LOCAL_PORT_IN_USE
        } else {
            ERROR_LOCAL_LISTEN_FAILED
        };
        io::Error::new(
            err.kind(),
            format!(
                "{{\"error_code\":\"{code}\",\"error\":\"无法监听 {listen}: {}\"}}",
                json_escape(&err.to_string())
            ),
        )
    })
}

struct OpenedForward {
    ready: ForwardReadyFrame,
    window: Option<u32>,
    admitted_at: Instant,
}

fn open_forward_session(
    write: &Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync>,
    read: &mut (dyn FnMut() -> io::Result<Option<String>> + Send),
    open_line: &str,
    group: Option<&ForwardGroup>,
) -> io::Result<OpenedForward> {
    check_group_startup(group)?;
    (write)(open_line)?;
    match wait_for_ready(read, group)? {
        ReadyOutcome::Ready(mut ready) => {
            if group.is_some() {
                let Some(instance) = ready
                    .daemon_instance_id
                    .as_deref()
                    .and_then(|value| uuid::Uuid::parse_str(value).ok())
                    .filter(|id| !id.is_nil())
                else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "missing or invalid daemon_instance_id in @forward-ready; upgrade the target daemon for --map",
                    ));
                };
                ready.daemon_instance_id = Some(instance.to_string());
            }
            let admitted_at = Instant::now();
            let offer = ForwardCreditFrame {
                forward_id: ready.forward_id.clone(),
                stream_id: None,
                chunks: MAX_WINDOW_CHUNKS,
            };
            (write)(&offer.to_wire_message())?;
            let window = wait_for_credit_window(read, &offer, group)?;
            if window.is_some() {
                (write)("@forward-credit {\"ready\":true}")?;
            }
            Ok(OpenedForward {
                ready,
                window,
                admitted_at,
            })
        }
        ReadyOutcome::Rejected { code, message } => {
            let message = if group.is_some() && message.contains("require_daemon_instance") {
                format!("{message}; upgrade the target daemon for --map")
            } else {
                message
            };
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{{\"error_code\":\"{code}\",\"error\":\"{}\"}}",
                    json_escape(&message)
                ),
            ))
        }
    }
}

fn render_forward_open_line(request: &ForwardOpenRequest) -> String {
    let listen = request
        .listen
        .as_deref()
        .map(|value| format!(",\"listen\":\"{}\"", json_escape(value)))
        .unwrap_or_default();
    let ttl = request
        .ttl_ms
        .map(|value| format!(",\"ttl_ms\":{value}"))
        .unwrap_or_default();
    let require_instance = if request.require_daemon_instance {
        ",\"require_daemon_instance\":true"
    } else {
        ""
    };
    format!(
        "@forward:{{\"remote\":\"{}\"{listen}{ttl},\"allow_non_loopback_dial\":{}{require_instance}}}",
        json_escape(&request.remote),
        request.allow_non_loopback_dial
    )
}

// ---------------------------------------------------------------------------
// stream 线程
// ---------------------------------------------------------------------------

fn accept_stream(
    socket: TcpStream,
    peer: SocketAddr,
    forward_id: &str,
    streams: &StreamMap,
    frame_tx: &SyncSender<OutboundFrame>,
    counters: &Arc<ForwardCounters>,
    window: Option<u32>,
) {
    // 监听 socket 是 nonblocking 的; BSD/macOS 会把 O_NONBLOCK 继承给 accept 出来的
    // socket (Linux 不会)。不显式清掉, 本机连接第一次读不到字节就会以 `local_reset`
    // 直接关流 —— 那条判据只在 Linux 上成立。
    if socket.set_nonblocking(false).is_err() {
        return;
    }
    let _ = socket.set_nodelay(true);
    let Ok(read_socket) = socket.try_clone() else {
        return;
    };
    // Windows 上 shutdown 叫不醒另一句柄上阻塞的 read; 定时醒来才能看到 closed。
    let _ = read_socket.set_read_timeout(Some(Duration::from_millis(250)));
    let (slot, rx) = Stream::new(window);
    if slot.attach_socket(&socket).is_err() {
        return;
    }
    let stream_id = {
        let mut map = match streams.lock() {
            Ok(map) => map,
            Err(_) => return,
        };
        // 与 daemon 侧同一个上限: 每条流两边各占 2 线程 + 2 fd, 不设限就会撞 ulimit。
        if map.len() >= super::MAX_STREAMS_PER_SESSION {
            drop(map);
            counters.rejected.fetch_add(1, Ordering::SeqCst);
            let _ = socket.shutdown(Shutdown::Both);
            return;
        }
        let stream_id = counters.streams_total.load(Ordering::SeqCst) as u32 + 1;
        counters.streams_total.fetch_add(1, Ordering::SeqCst);
        counters.streams_open.fetch_add(1, Ordering::SeqCst);
        map.insert(stream_id, Arc::clone(&slot));
        stream_id
    };

    log::debug!(
        "forward stream accepted: forward_id={forward_id}, stream_id={stream_id}, peer={peer}"
    );
    let connect = ControlFrame::ForwardConnect(ForwardConnectFrame {
        forward_id: forward_id.to_owned(),
        stream_id,
    });
    if frame_tx.send(OutboundFrame::Control(connect)).is_err() {
        abort_stream(streams, counters, stream_id);
        return;
    }

    let writer = {
        let slot = Arc::clone(&slot);
        let streams = Arc::clone(streams);
        let counters = Arc::clone(counters);
        let frame_tx = frame_tx.clone();
        let forward_id = forward_id.to_owned();
        thread::Builder::new()
            .name(format!("rdog-forward-stream-w-{stream_id}"))
            .spawn(move || {
                stream_writer(
                    socket,
                    rx,
                    slot,
                    streams,
                    counters,
                    frame_tx,
                    &forward_id,
                    stream_id,
                )
            })
    };
    if writer.is_err() {
        abort_stream(streams, counters, stream_id);
        return;
    }

    let reader = {
        let slot = Arc::clone(&slot);
        let streams = Arc::clone(streams);
        let counters = Arc::clone(counters);
        let frame_tx = frame_tx.clone();
        let forward_id = forward_id.to_owned();
        thread::Builder::new()
            .name(format!("rdog-forward-stream-r-{stream_id}"))
            .spawn(move || {
                stream_reader(
                    read_socket,
                    slot,
                    streams,
                    counters,
                    frame_tx,
                    &forward_id,
                    stream_id,
                )
            })
    };
    if reader.is_err() {
        abort_stream(streams, counters, stream_id);
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_writer(
    mut socket: TcpStream,
    commands: Receiver<StreamCommand>,
    slot: Arc<Stream>,
    streams: StreamMap,
    counters: Arc<ForwardCounters>,
    frame_tx: SyncSender<OutboundFrame>,
    forward_id: &str,
    stream_id: u32,
) {
    while let Ok(command) = commands.recv() {
        if slot.closed.load(Ordering::SeqCst) {
            break;
        }
        match command {
            StreamCommand::Data(bytes) => {
                if let Err(err) = socket.write_all(&bytes) {
                    log::debug!(
                        "forward 本地写失败: forward_id={forward_id}, stream_id={stream_id}, error={err}"
                    );
                    let _ = frame_tx.send(OutboundFrame::Control(
                        ControlFrame::ForwardStreamClosed(ForwardStreamClosedFrame {
                            forward_id: forward_id.to_owned(),
                            stream_id,
                            reason: "local_reset".to_owned(),
                        }),
                    ));
                    abort_stream(&streams, &counters, stream_id);
                    return;
                }
                counters
                    .bytes_down
                    .fetch_add(bytes.len() as u64, Ordering::SeqCst);
                if let Some(frame) = slot.credit_after_write(forward_id, stream_id) {
                    if frame_tx.send(OutboundFrame::Control(frame)).is_err() {
                        break;
                    }
                }
            }
            StreamCommand::Eof => {
                let _ = socket.shutdown(Shutdown::Write);
                slot.write_eof.store(true, Ordering::SeqCst);
                if slot.read_eof.load(Ordering::SeqCst) {
                    break;
                }
            }
            StreamCommand::Close => {
                log::debug!("forward stream 写线程收到 Close: stream_id={stream_id}");
                break;
            }
        }
    }
    log::debug!(
        "forward stream 写线程退出: forward_id={forward_id}, stream_id={stream_id}, remote_eof={}",
        slot.write_eof.load(Ordering::SeqCst)
    );
    // 队列已排空 (Close/Eof 都是队列里的最后一件事), 这时才关 socket:
    // 先 shutdown 会把还没写给本机应用的字节一起丢掉。
    abort_stream(&streams, &counters, stream_id);
}

#[allow(clippy::too_many_arguments)]
fn stream_reader(
    mut socket: TcpStream,
    slot: Arc<Stream>,
    streams: StreamMap,
    counters: Arc<ForwardCounters>,
    frame_tx: SyncSender<OutboundFrame>,
    forward_id: &str,
    stream_id: u32,
) {
    let mut buffer = vec![0_u8; FORWARD_CHUNK_BYTES];
    while slot.wait_to_read() {
        match socket.read(&mut buffer) {
            Ok(0) => {
                if slot.closed.load(Ordering::SeqCst) {
                    return;
                }
                log::debug!(
                    "forward 本机应用半关闭: forward_id={forward_id}, stream_id={stream_id}"
                );
                let _ = frame_tx.send(OutboundFrame::Control(ControlFrame::ForwardEof(
                    ForwardEofFrame {
                        forward_id: forward_id.to_owned(),
                        stream_id,
                    },
                )));
                slot.read_eof.store(true, Ordering::SeqCst);
                if slot.write_eof.load(Ordering::SeqCst) {
                    finish_stream(&streams, &counters, stream_id);
                }
                return;
            }
            Ok(len) => {
                if !slot.spend_credit() {
                    return;
                }
                let frame = OutboundFrame::Data {
                    stream_id,
                    bytes: buffer[..len].to_vec(),
                };
                if frame_tx.send(frame).is_err() {
                    abort_stream(&streams, &counters, stream_id);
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
                if !slot.closed.load(Ordering::SeqCst) {
                    log::debug!(
                        "forward 本地读失败: forward_id={forward_id}, stream_id={stream_id}, error={err}"
                    );
                    let _ = frame_tx.send(OutboundFrame::Control(
                        ControlFrame::ForwardStreamClosed(ForwardStreamClosedFrame {
                            forward_id: forward_id.to_owned(),
                            stream_id,
                            reason: "local_reset".to_owned(),
                        }),
                    ));
                }
                abort_stream(&streams, &counters, stream_id);
                return;
            }
        }
    }
}

fn stream_slot(streams: &StreamMap, stream_id: u32) -> Option<Arc<Stream>> {
    streams.lock().ok()?.get(&stream_id).cloned()
}

fn push_stream(
    streams: &StreamMap,
    counters: &ForwardCounters,
    stream_id: u32,
    command: StreamCommand,
) -> io::Result<()> {
    if let Some(slot) = stream_slot(streams, stream_id) {
        if !slot.push(command)? {
            log::warn!("forward 本地写入积压超过队列上限, 关闭该流: stream_id={stream_id}");
            abort_stream(streams, counters, stream_id);
        }
    }
    Ok(())
}

fn finish_stream(streams: &StreamMap, counters: &ForwardCounters, stream_id: u32) {
    let _ = push_stream(streams, counters, stream_id, StreamCommand::Close);
}

fn abort_stream(streams: &StreamMap, counters: &ForwardCounters, stream_id: u32) {
    let slot = streams
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&stream_id));
    if let Some(slot) = slot {
        counters.streams_open.fetch_sub(1, Ordering::SeqCst);
        slot.close();
    }
}

fn shutdown_all_streams(streams: &StreamMap) {
    let drained = match streams.lock() {
        Ok(mut map) => std::mem::take(&mut *map),
        Err(_) => return,
    };
    for slot in drained.into_values() {
        slot.close();
    }
}

// ---------------------------------------------------------------------------
// 帧收发
// ---------------------------------------------------------------------------

fn drain_frames(
    write: Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync>,
    frames: Receiver<OutboundFrame>,
    stop_flag: &AtomicBool,
    counters: &ForwardCounters,
    forward_id: &str,
) -> io::Result<()> {
    while let Ok(frame) = frames.recv() {
        if stop_flag.load(Ordering::SeqCst) {
            continue;
        }
        let (frame, bytes_up) = match frame {
            OutboundFrame::Control(frame) => (frame, 0),
            OutboundFrame::Data { stream_id, bytes } => (
                ControlFrame::ForwardData(ForwardDataFrame {
                    forward_id: forward_id.to_owned(),
                    stream_id,
                    data: BASE64_STANDARD.encode(&bytes),
                }),
                bytes.len() as u64,
            ),
        };
        write(&frame.to_wire_message()).inspect_err(|err| {
            log::debug!("forward 会话写入失败: {err}");
        })?;
        if bytes_up != 0 {
            counters.bytes_up.fetch_add(bytes_up, Ordering::SeqCst);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn dispatch_frames(
    mut read: Box<dyn FnMut() -> io::Result<Option<String>> + Send>,
    forward_id: &str,
    streams: &StreamMap,
    counters: &Arc<ForwardCounters>,
    control_lost: &Arc<AtomicBool>,
    remote_closed: &Arc<Mutex<Option<String>>>,
    stop_flag: &Arc<AtomicBool>,
    window: Option<u32>,
) {
    loop {
        match read() {
            Ok(Some(line)) => {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    continue;
                }
                if let Err(err) =
                    handle_downstream_frame(trimmed, forward_id, streams, counters, remote_closed)
                {
                    log::warn!("forward 下行帧处理失败: {err}");
                    if window.is_some() {
                        break;
                    }
                }
            }
            Ok(None) => break,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                continue;
            }
            Err(err) => {
                log::debug!("forward 会话读结束: {err}");
                break;
            }
        }
    }
    if remote_closed
        .lock()
        .map(|value| value.is_none())
        .unwrap_or(true)
    {
        control_lost.store(true, Ordering::SeqCst);
    }
    stop_flag.store(true, Ordering::SeqCst);
}

fn handle_downstream_frame(
    line: &str,
    forward_id: &str,
    streams: &StreamMap,
    counters: &Arc<ForwardCounters>,
    remote_closed: &Arc<Mutex<Option<String>>>,
) -> io::Result<()> {
    if let Some(frame) = ForwardCreditFrame::parse_wire_message(line)? {
        if frame.forward_id == forward_id {
            if let Some(slot) = frame
                .stream_id
                .and_then(|stream_id| stream_slot(streams, stream_id))
            {
                slot.grant_credit(frame.chunks)?;
            }
        }
        return Ok(());
    }

    if let Some(payload) = line.strip_prefix("@forward-data ") {
        let frame = ForwardDataFrame::parse_object_payload(payload)?;
        if frame.forward_id != forward_id {
            return Ok(());
        }
        let bytes = match BASE64_STANDARD.decode(frame.data.as_bytes()) {
            Ok(bytes) => bytes,
            Err(err) => {
                log::warn!("forward 下行 base64 解码失败: {err}");
                return Ok(());
            }
        };
        push_stream(
            streams,
            counters,
            frame.stream_id,
            StreamCommand::Data(bytes),
        )?;
        return Ok(());
    }

    if let Some(payload) = line.strip_prefix("@forward-eof ") {
        let frame = ForwardEofFrame::parse_object_payload(payload)?;
        if frame.forward_id == forward_id {
            push_stream(streams, counters, frame.stream_id, StreamCommand::Eof)?;
        }
        return Ok(());
    }

    if let Some(payload) = line.strip_prefix("@forward-stream-closed ") {
        let frame = ForwardStreamClosedFrame::parse_object_payload(payload)?;
        if frame.forward_id == forward_id {
            log::info!(
                "forward stream 由 daemon 结束: stream_id={}, reason={}",
                frame.stream_id,
                frame.reason
            );
            if frame.reason == "peer_closed" {
                finish_stream(streams, counters, frame.stream_id);
            } else {
                abort_stream(streams, counters, frame.stream_id);
            }
        }
        return Ok(());
    }

    if let Some(payload) = line.strip_prefix("@forward-connect-failed ") {
        let frame = ForwardConnectFailedFrame::parse_object_payload(payload)?;
        if frame.forward_id == forward_id {
            log::info!(
                "forward stream 拨号失败: stream_id={}, code={}, message={}",
                frame.stream_id,
                frame.code,
                frame.message
            );
            abort_stream(streams, counters, frame.stream_id);
        }
        return Ok(());
    }

    if let Some(payload) = line.strip_prefix("@forward-closed ") {
        let frame = ForwardClosedFrame::parse_object_payload(payload)?;
        if let Ok(mut guard) = remote_closed.lock() {
            *guard = Some(frame.reason);
        }
        return Ok(());
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// 建立阶段的回执与拒绝分类
// ---------------------------------------------------------------------------

enum ReadyOutcome {
    Ready(ForwardReadyFrame),
    Rejected { code: String, message: String },
}

fn wait_for_ready(
    read: &mut (dyn FnMut() -> io::Result<Option<String>> + Send),
    group: Option<&ForwardGroup>,
) -> io::Result<ReadyOutcome> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        check_group_startup(group)?;
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "{\"error_code\":\"forward_open_timeout\",\"error\":\"daemon 未在 10s 内回 @forward-ready\"}",
            ));
        }

        let line = match read() {
            Ok(Some(line)) => line,
            // 读侧给了读超时 (TCP 250ms 轮询): 超时只是「这一轮到点」, 不是结论。
            Ok(None) => {
                let message = if group.is_some() {
                    "会话在 @forward-ready 之前被关闭; 检查连接, 若目标是旧版请升级 (upgrade the target daemon for --map)"
                } else {
                    "会话在 @forward-ready 之前被关闭"
                };
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    serde_json::json!({"error_code": "forward_open_aborted", "error": message})
                        .to_string(),
                ));
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            Err(err) => return Err(err),
        };

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(payload) = trimmed.strip_prefix("@forward-ready ") {
            return Ok(ReadyOutcome::Ready(
                ForwardReadyFrame::parse_object_payload(payload)?,
            ));
        }

        if trimmed.starts_with("@response ") {
            return Ok(classify_open_rejection(trimmed));
        }

        // ready 之前出现别的帧 (例如 pong) 不该发生, 记一行继续等。
        log::debug!("forward ready 前收到意外帧: {trimmed}");
    }
}

fn wait_for_credit_window(
    read: &mut (dyn FnMut() -> io::Result<Option<String>> + Send),
    offer: &ForwardCreditFrame,
    group: Option<&ForwardGroup>,
) -> io::Result<Option<u32>> {
    let deadline = Instant::now() + READY_TIMEOUT;
    while Instant::now() < deadline {
        check_group_startup(group)?;
        let line = match read() {
            Ok(Some(line)) => line,
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "forward closed during credit negotiation",
                ))
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            Err(err) => return Err(err),
        };
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(response) = line.strip_prefix("@response ") {
            let response: serde_json::Value = serde_json::from_str(response)?;
            if response["code"] == 64 && response["error"] == "不支持的控制指令类型: forward-credit"
            {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("forward credit negotiation rejected: {response}"),
            ));
        }
        if line.starts_with("@forward-closed ") {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "forward closed during credit negotiation",
            ));
        }
        if let Some(reply) = ForwardCreditFrame::parse_wire_message(line)? {
            if reply.forward_id == offer.forward_id
                && reply.stream_id.is_none()
                && (1..=offer.chunks).contains(&reply.chunks)
            {
                return Ok(Some(reply.chunks));
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid forward credit window reply",
            ));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "forward credit negotiation timed out",
    ))
}

fn check_group_startup(group: Option<&ForwardGroup>) -> io::Result<()> {
    if group.is_some_and(ForwardGroup::is_stopping) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "forward group stopped",
        ));
    }
    Ok(())
}

/// 把「期待 `@forward-ready` 却收到 `@response`」分成三类:
/// 新 daemon 的明确拒绝 (带 `error_code`) / 老 daemon 不认识这个指令 / 其它错误。
fn classify_open_rejection(line: &str) -> ReadyOutcome {
    if let Some(code) = extract_json_string_field(line, "error_code") {
        return ReadyOutcome::Rejected {
            code,
            message: extract_json_string_field(line, "error").unwrap_or_else(|| line.to_owned()),
        };
    }
    let unsupported = line.contains("不支持的控制指令类型")
        || line.contains("unsupported")
        || line.contains("forward_requires_streaming_session");
    ReadyOutcome::Rejected {
        code: if unsupported {
            "unsupported_by_target".to_owned()
        } else {
            "forward_open_rejected".to_owned()
        },
        message: line.to_owned(),
    }
}

fn print_receipt(
    ready: &ForwardReadyFrame,
    options: &ForwardClientOptions,
    bound: SocketAddr,
    exposed: bool,
) {
    if options.json {
        println!(
            "{{\"ok\":true,\"forward_id\":\"{}\",\"listen\":\"{}\",\"remote\":\"{}\",\"ttl_ms\":{},\"exposed\":{},\"dial_policy\":\"{}\",\"client_declared\":{},\"target\":\"{}\"}}",
            ready.forward_id,
            bound,
            ready.remote,
            ready.ttl_ms,
            exposed,
            ready.dial_policy,
            options.allow_non_loopback_dial,
            json_escape(&options.target_label)
        );
        return;
    }

    println!(
        "forward {bound} -> {} via {} (forward_id={})",
        ready.remote, options.target_label, ready.forward_id
    );
    if exposed {
        println!("warning: 监听在 {bound} 上, 本机之外也能连进来 (只有显式 --listen 才会这样)");
    }
    println!(
        "ttl={}s dial_policy={}  ctrl-c 结束; `rdog forward --list` 查看, `rdog forward --close {}` 结束",
        options.ttl.as_secs(),
        ready.dial_policy,
        ready.forward_id
    );
}

// ---------------------------------------------------------------------------
// JSON 小工具
// ---------------------------------------------------------------------------

pub(crate) fn json_escape(input: &str) -> String {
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

fn extract_json_string_field(input: &str, field: &str) -> Option<String> {
    let marker = format!("\"{field}\":\"");
    let start = input.find(&marker)? + marker.len();
    let tail = &input[start..];
    let mut escaped = false;
    let mut value = String::new();
    for ch in tail.chars() {
        if escaped {
            match ch {
                'n' => value.push('\n'),
                'r' => value.push('\r'),
                't' => value.push('\t'),
                other => value.push(other),
            }
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => return Some(value),
            other => value.push(other),
        }
    }
    None
}

fn extract_json_u64(input: &str, field: &str) -> Option<u64> {
    let marker = format!("\"{field}\":");
    let start = input.find(&marker)? + marker.len();
    let digits: String = input[start..]
        .trim_start()
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn extract_json_bool(input: &str, field: &str) -> Option<bool> {
    let marker = format!("\"{field}\":");
    let start = input.find(&marker)? + marker.len();
    if input[start..].starts_with("true") {
        Some(true)
    } else if input[start..].starts_with("false") {
        Some(false)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// 状态快照 (~/.rdog/forward/)
// ---------------------------------------------------------------------------

pub(crate) fn state_dir() -> io::Result<PathBuf> {
    let base = crate::config::resolve_user_config_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "无法解析用户目录: 未设置 $HOME (unix) / %USERPROFILE% (Windows)",
        )
    })?;
    Ok(base.join("forward"))
}

fn state_file_path(forward_id: &str) -> PathBuf {
    state_dir()
        .map(|dir| dir.join(format!("{forward_id}.json")))
        .unwrap_or_else(|_| PathBuf::from(format!("{forward_id}.json")))
}

fn stop_marker_path(forward_id: &str) -> PathBuf {
    state_dir()
        .map(|dir| dir.join(format!("{forward_id}.stop")))
        .unwrap_or_else(|_| PathBuf::from(format!("{forward_id}.stop")))
}

fn remove_member_snapshot(forward_id: &str) {
    let state_path = state_file_path(forward_id);
    let _ = fs::remove_file(&state_path);
    let _ = fs::remove_file(state_path.with_extension("json.tmp"));
    let _ = fs::remove_file(stop_marker_path(forward_id));
}

#[derive(Clone)]
struct SnapshotSource {
    row: ForwardSnapshot,
    counters: Arc<ForwardCounters>,
}

impl SnapshotSource {
    fn sample(&self, now: u128) -> ForwardSnapshot {
        let c = &self.counters;
        ForwardSnapshot {
            bytes_up: c.bytes_up.load(Ordering::SeqCst),
            bytes_down: c.bytes_down.load(Ordering::SeqCst),
            streams_open: c.streams_open.load(Ordering::SeqCst),
            streams_total: c.streams_total.load(Ordering::SeqCst),
            rejected: c.rejected.load(Ordering::SeqCst),
            sampled_at_unix_ms: now,
            ..self.row.clone()
        }
    }
}

fn unix_now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis())
        .unwrap_or_default()
}

fn write_snapshot(path: &Path, payload: &impl Serialize) -> io::Result<()> {
    fs::rename(stage_snapshot(path, payload)?, path)
}

fn stage_snapshot(path: &Path, payload: &impl Serialize) -> io::Result<PathBuf> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    // 原子写: 读者可能正在读同一份文件, 半截 JSON 会被读成「损坏」。
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec(payload)?)?;
    Ok(tmp)
}

/// `rdog forward --list` 的一行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ForwardSnapshot {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub pid: u32,
    pub target: String,
    pub listen: String,
    pub remote: String,
    pub status: String,
    pub exposed: bool,
    /// 空串 = 老快照 (写入时还没有这个字段)。
    pub dial_policy: String,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub streams_open: u64,
    pub streams_total: u64,
    pub rejected: u64,
    pub created_at: String,
    pub sampled_at_unix_ms: u128,
}

impl ForwardSnapshot {
    pub(crate) fn is_stale(&self, now_unix_ms: u128) -> bool {
        // 属主每 500ms 重写快照: 超过 5s 没更新 = 属主已经没了 (崩溃/被杀)。
        // 这条判据不依赖 pid 复用; unix 上再叠一层 pid 存活检查 (见 process_alive)。
        if now_unix_ms.saturating_sub(self.sampled_at_unix_ms) > 5_000 {
            return true;
        }
        !super::process_alive(self.pid)
    }
}

pub(crate) fn read_snapshots() -> io::Result<Vec<ForwardSnapshot>> {
    let dir = state_dir()?;
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let now = unix_now_ms();

    let mut snapshots = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) == Some("group") {
            if let Some(rows) = group::read_group_snapshot(&path, now) {
                snapshots.extend(rows);
            }
            continue;
        }
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(snapshot) = parse_snapshot(&text) else {
            continue;
        };
        if snapshot.is_stale(now) {
            let _ = fs::remove_file(&path);
            continue;
        }
        if snapshot.group_id.is_none() {
            snapshots.push(snapshot);
        }
    }
    snapshots.sort_by(|left, right| left.created_at.cmp(&right.created_at));
    Ok(snapshots)
}

fn parse_snapshot(text: &str) -> Option<ForwardSnapshot> {
    Some(ForwardSnapshot {
        id: extract_json_string_field(text, "id")?,
        group_id: extract_json_string_field(text, "group_id"),
        pid: extract_json_u64(text, "pid")? as u32,
        target: extract_json_string_field(text, "target").unwrap_or_default(),
        listen: extract_json_string_field(text, "listen").unwrap_or_default(),
        remote: extract_json_string_field(text, "remote").unwrap_or_default(),
        status: extract_json_string_field(text, "status").unwrap_or_default(),
        exposed: extract_json_bool(text, "exposed").unwrap_or(false),
        dial_policy: extract_json_string_field(text, "dial_policy").unwrap_or_default(),
        bytes_up: extract_json_u64(text, "bytes_up").unwrap_or_default(),
        bytes_down: extract_json_u64(text, "bytes_down").unwrap_or_default(),
        streams_open: extract_json_u64(text, "streams_open").unwrap_or_default(),
        streams_total: extract_json_u64(text, "streams_total").unwrap_or_default(),
        rejected: extract_json_u64(text, "rejected").unwrap_or_default(),
        created_at: extract_json_string_field(text, "created_at").unwrap_or_default(),
        sampled_at_unix_ms: extract_json_u64(text, "sampled_at_unix_ms").unwrap_or_default()
            as u128,
    })
}

/// 请求某条转发结束 (写 `<id>.stop` 标记, 属主 200ms 内发现)。
///
/// 返回 `Ok(None)` = 没有这条转发。
pub(crate) fn request_close(forward_id: &str) -> io::Result<Option<ForwardSnapshot>> {
    let snapshots = read_snapshots()?;
    let Some(snapshot) = snapshots
        .into_iter()
        .find(|item| item.id == forward_id || item.group_id.as_deref() == Some(forward_id))
    else {
        return Ok(None);
    };
    let owner = snapshot.group_id.as_deref().unwrap_or(&snapshot.id);
    let path = stop_marker_path(owner);
    let state_path = match snapshot.group_id.as_deref() {
        Some(group_id) => group::group_snapshot_path(group_id)?,
        None => state_file_path(&snapshot.id),
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&path, b"stop")?;
    if !state_path.exists() {
        let _ = fs::remove_file(path);
    }
    Ok(Some(snapshot))
}
