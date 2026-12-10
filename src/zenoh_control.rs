use std::{
    collections::HashSet,
    io::{self, IsTerminal, Stdin},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::fd::AsRawFd;

#[cfg(unix)]
use std::path::PathBuf;

#[cfg(unix)]
use termios::{tcflush, TCIFLUSH};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    System::Console::{FlushConsoleInputBuffer, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE},
};

use zenoh::Wait;

mod client_pty;
mod daemon_bridge;
mod session_payload;
mod target_resolve;

use self::client_pty::{
    build_client_session_bridge, close_client_session_bridge, execute_remote_request,
    run_client_forward_over_session_bridge, run_client_pty_attach_over_session_bridge_owned,
    run_client_pty_over_session_bridge_owned,
    run_client_pty_over_session_bridge_tty, ZenohClientSessionBridge,
};
use self::daemon_bridge::open_daemon_session_bridge;
use self::session_payload::{parse_session_bridge_request, parse_session_open_payload};
use self::target_resolve::{
    acquire_daemon_name_guard, ensure_unique_daemon_name, log_target_if_changed, resolve_target,
    ResolvedTarget,
};

use crate::{
    config::{KeyInputEventsConfig, ObservationConfig},
    control_actions::{KeyInputEventSink, SystemControlActionExecutor},
    control_client_input::ControlStdinAction,
    control_core::{parse_and_execute_control_line, render_protocol_error_response},
    control_display::ControlResponseDisplay,
    control_frames::{default_savefile_directory, ControlFrame},
    control_observation::initialize_durable_observation_state,
    control_protocol::{
        parse_control_line, ControlCommand, ControlParseResult, KeyMode, KeyRequest,
    },
    control_session::{route_line_control_result_frame, ControlPeerSession},
    zenoh_identity::{
        build_alive_key, build_alive_key_with_root, build_control_key, build_control_key_with_root,
        build_key_input_key, build_session_to_control_key_with_root, KEYEXPR_ROOT,
        LEGACY_KEYEXPR_ROOT,
    },
    zenoh_runtime,
};

/// daemon 已解析完成、等待 ownership guard 后执行的 unixpipe 启动参数。
#[cfg(unix)]
#[derive(Debug, Clone)]
pub struct ZenohUnixpipeStartupConfig {
    pub base_path: PathBuf,
    pub local_default: bool,
    /// base 是否由用户显式配置(决定是否需要旧格式兼容守卫)。
    pub shared: bool,
}

/// daemon 侧运行时所需的最小参数。
#[derive(Debug, Clone)]
pub struct ZenohDaemonRuntimeConfig {
    pub namespace: String,
    pub daemon_name: String,
    pub listen_endpoints: Vec<String>,
    pub scout_interfaces: Option<String>,
    pub request_timeout_ms: u64,
    pub startup_guard_window_ms: u64,
    pub key_input_events: KeyInputEventsConfig,
    pub discovery: crate::config::LanDiscoveryConfig,
    pub observation: ObservationConfig,
    pub file_transfer: crate::config::FileTransferConfig,
    pub coding: crate::coding::model::CodingConfig,
    /// `@key` 的送达后端 (2026-08-03 wayfinder #37)。
    pub key_delivery_backend: crate::config::KeyDeliveryBackend,
    /// 认证开关 (issue #81): 凭证生命周期挂接用。
    pub auth: crate::config::AuthConfig,
    /// TLS 机密性开关 (issue #88)。
    pub tls: crate::config::TlsConfig,
    #[cfg(unix)]
    pub unixpipe_startup: Option<ZenohUnixpipeStartupConfig>,
}

pub fn run_router_daemon(config: ZenohDaemonRuntimeConfig, shell: &str) -> io::Result<()> {
    config
        .coding
        .validate()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    if config.coding.enabled && !config.auth.enabled {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "coding requires authentication",
        ));
    }
    let alive_key = build_alive_key(&config.namespace, &config.daemon_name);
    let control_key = build_control_key(&config.namespace, &config.daemon_name);
    let legacy_alive_key =
        build_alive_key_with_root(LEGACY_KEYEXPR_ROOT, &config.namespace, &config.daemon_name);
    let legacy_control_key =
        build_control_key_with_root(LEGACY_KEYEXPR_ROOT, &config.namespace, &config.daemon_name);
    let member_id = crate::zenoh_identity::member_id_from_daemon_name(&config.daemon_name);
    // 先确认当前进程拥有 daemon identity,再执行任何会改写共享运行态的初始化。
    // 同名第二实例会在这里退出,无权删除第一实例正在使用的 FIFO。
    let _name_guard = acquire_daemon_name_guard(&config.namespace, &config.daemon_name)?;
    initialize_durable_observation_state(
        &config.observation,
        Some(&config.namespace),
        &config.daemon_name,
    )?;
    // Zenoh daemon 是与 TCP 并列的另一条启动路径: 漏了这一行, 走 zenoh 的 daemon 会接受
    // [file_transfer] 配置却永远不回收中断的传输 (注册表条目与半成品一直留着).
    crate::control_file_transfer::initialize_file_transfer_maintenance(
        &config.file_transfer,
        crate::control_file_transfer::TransferIndexIdentity {
            namespace: Some(config.namespace.clone()),
            daemon_name: config.daemon_name.clone(),
        },
    )?;

    // service-name 之外再锁定 canonical FIFO path,覆盖不同 daemon name 共用显式路径。
    // prepare 只有在 path guard 成功后才会执行 stale cleanup;guard 同时写
    // `<stem>.lock`/`<stem>.meta`,是 `rdog local list|clean` 的观测与回收依据。
    #[cfg(unix)]
    let unixpipe_path_guard = if let Some(unixpipe) = config.unixpipe_startup.as_ref() {
        let guard = zenoh_runtime::prepare_unixpipe_listener(
            &unixpipe.base_path,
            &config.namespace,
            &config.daemon_name,
            unixpipe.shared,
        )?;
        log::info!(
            "zenoh unixpipe fast path 启用: base={}",
            unixpipe.base_path.display()
        );
        Some(guard)
    } else {
        None
    };

    // local-default guard 与 router 主循环同生命周期,退出时统一清理 registry。
    #[cfg(unix)]
    let _local_default_guard = if let Some(unixpipe) = config.unixpipe_startup.as_ref() {
        if unixpipe.local_default {
            let guard = zenoh_runtime::register_local_default_daemon(
                &config.namespace,
                &config.daemon_name,
                &unixpipe.base_path,
            )?;
            log::info!(
                "zenoh unixpipe local-default 已注册: namespace={}, daemon_name={}",
                config.namespace,
                config.daemon_name
            );
            Some(guard)
        } else {
            None
        }
    } else {
        None
    };

    // RAI-383: serial 端点在 Zenoh 侧是惰性的, 打不开的设备也会进入公开
    // locator 集合。这里先剔除实际不可用的 serial endpoint, 必选入口
    // (tcp/udp/tls/unixpipe) 保持原样交给 Zenoh 绑定, 失败仍然致命。
    let listen_plan = zenoh_runtime::plan_listen_endpoints(&config.listen_endpoints)?;
    for dropped in &listen_plan.dropped {
        log::warn!(
            "serial listen endpoint 不可用, 已从对外通告的 locator 集合剔除: endpoint={}, 原因={}, 影响=daemon 照常启动, 但该串口不再出现在 `Zenoh can be reached at` 的 locator 里, 对端无法按它建立 serial link; 改法=修正 [zenoh].listen_endpoints 里的这一条(设备路径写错/设备未插/被独占), 不需要串口就删掉或注释掉",
            dropped.endpoint,
            dropped.reason
        );
    }

    // TLS 机密性 (issue #88, spec: specs/rdog-tls-plan.md): enabled 时 listen
    // 的 tcp/ 切换 tls/ 并注入 ~/.rdog/tls/ 材料; unixpipe/serial 前缀不动。
    let (listen_endpoints, tls_listen) = if config.tls.enabled {
        let user_config_dir = crate::config::resolve_user_config_dir().ok_or_else(|| {
            io::Error::other("无法定位用户配置目录 (~/.rdog/tls), TLS 材料无处安放")
        })?;
        let tls_dir = user_config_dir.join(crate::tls_material::TLS_DIR_NAME);
        let daemon_cert = tls_dir.join("daemon/cert.pem");
        let daemon_key = tls_dir.join("daemon/key.pem");
        if !daemon_cert.exists() || !daemon_key.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "[tls] enabled 但缺少 daemon 证书材料 ({} / {}), 请先 rdog auth tls-init",
                    daemon_cert.display(),
                    daemon_key.display()
                ),
            ));
        }
        let tls_config = zenoh_runtime::TlsListenConfig {
            listen_private_key: daemon_key,
            listen_certificate: daemon_cert,
            // mTLS: 用同一自建 CA 验客户端 (client 套件同 CA 签发)
            root_ca_certificate: if config.tls.enable_mtls {
                Some(tls_dir.join("ca.pem"))
            } else {
                None
            },
            enable_mtls: config.tls.enable_mtls,
        };
        let switched: Vec<String> = listen_plan
            .endpoints
            .iter()
            .map(|endpoint| {
                if let Some(rest) = endpoint.strip_prefix("tcp/") {
                    format!("tls/{rest}")
                } else {
                    endpoint.clone()
                }
            })
            .collect();
        log::info!(
            "tls enabled: endpoints tcp->tls switched (mtls={})",
            config.tls.enable_mtls
        );
        (switched, Some(tls_config))
    } else {
        (listen_plan.endpoints.clone(), None)
    };

    let user_config_dir = crate::config::resolve_user_config_dir()
        .ok_or_else(|| io::Error::other("无法定位用户配置目录 (~/.rdog), 认证凭证无处安放"))?;
    let credentials = crate::auth_credentials::AuthCredentials::load_or_generate(&user_config_dir)
        .map_err(|err| io::Error::other(format!("认证凭证加载失败: {err}")))?;
    let auth_dictionary = if config.auth.enabled {
        Some(credentials.create_zenoh_dictionary(&user_config_dir)?)
    } else {
        log::warn!(
            "auth DISABLED by config — 任何能连到本 daemon 的主体都可下发任意控制, 仅限迁移期使用"
        );
        None
    };
    let session = zenoh_runtime::open_router_session_tls(
        &listen_endpoints,
        auth_dictionary.as_deref(),
        tls_listen.as_ref(),
        config.scout_interfaces.as_deref(),
    );
    if let Some(dictionary) = auth_dictionary {
        if let Err(err) = dictionary.close() {
            log::warn!("回收 Zenoh 认证字典失败: {err}");
        }
        if session.is_ok() {
            log::info!("auth enabled (usrpwd)");
        }
    }
    let session = session?;

    // FIFO 由 Zenoh 的 unixpipe link 创建,mode 受 umask 影响(常见 0644)。
    // 运行目录已经是 0700,这里把 FIFO 本身再收到 0600,作为第二道门。
    #[cfg(unix)]
    if let Some(guard) = unixpipe_path_guard.as_ref() {
        guard.restrict_fifo_permissions()?;
    }
    ensure_unique_daemon_name(
        &session,
        &config.namespace,
        &config.daemon_name,
        Duration::from_millis(config.startup_guard_window_ms),
    )?;

    let _token = session
        .liveliness()
        .declare_token(&alive_key)
        .wait()
        .map_err(to_io_error)?;
    let _legacy_token = session
        .liveliness()
        .declare_token(&legacy_alive_key)
        .wait()
        .map_err(to_io_error)?;
    let key_input_event_publisher = declare_key_input_event_publisher(&session, &config)?;
    let key_input_event_key = key_input_event_publisher
        .as_ref()
        .map(|publisher| publisher.keyexpr.clone())
        .unwrap_or_else(|| "<disabled>".to_owned());
    let mut executor =
        build_router_control_executor(key_input_event_publisher, config.key_delivery_backend);
    if config.coding.enabled {
        let service = crate::coding::manager::CodingService::new(config.coding.clone())
            .map_err(io::Error::other)?;
        executor = executor.with_coding_service(Arc::new(service));
    }
    let active_session_bridges = Arc::new(Mutex::new(HashSet::new()));

    let queryable = session
        .declare_queryable(&control_key)
        .complete(true)
        .with(control_query_handler(
            &session,
            KEYEXPR_ROOT,
            &config.namespace,
            shell,
            &control_key,
            &executor,
            &active_session_bridges,
        ))
        .wait()
        .map_err(to_io_error)?;
    let legacy_queryable = session
        .declare_queryable(&legacy_control_key)
        .complete(true)
        .with(control_query_handler(
            &session,
            LEGACY_KEYEXPR_ROOT,
            &config.namespace,
            shell,
            &legacy_control_key,
            &executor,
            &active_session_bridges,
        ))
        .wait()
        .map_err(to_io_error)?;

    // 本机 fast path 登记 (RAI-385): daemon 以 zenoh 模式运行时 TCP inbound 被强制关闭,
    // 本机客户端只剩 zenoh 这条路; 登记控制 lane 后 `rdog control self` / `rdog control <port>`
    // 才能在不写地址的前提下找到它,并知道该端口说 zenoh 而不是 line-control。
    // 登记失败不阻断 daemon: 本机便利性不该让被控端起不来,只在日志里说清楚。
    //
    // 只在非 unix 登记: unix 的本机 fast path 已经是 unixpipe FIFO,再登记一份会让
    // "self 到底选了哪条 lane" 出现两个真相源(且会绕过 FIFO 的 unmanaged 拒绝语义)。
    #[cfg(not(unix))]
    let _local_daemon_guard = match crate::local_daemon_registry::register_local_daemon(
        &config.namespace,
        &config.daemon_name,
        crate::local_daemon_registry::LocalControlLane::Zenoh {
            connect_endpoints: crate::local_daemon_registry::loopback_zenoh_endpoints(
                &listen_endpoints,
            ),
        },
    ) {
        Ok(guard) => {
            log::info!(
                "本机 daemon 已登记: namespace={}, daemon_name={}",
                config.namespace,
                config.daemon_name
            );
            Some(guard)
        }
        Err(err) => {
            log::warn!(
                "本机 daemon 登记失败 (不影响远端接入, `rdog control self` 会不可用): {err}"
            );
            None
        }
    };

    // agent messaging Phase 3 (issue #75): 通配 sub card keyexpr,
    // daemon 缓存 per-agent 最新卡片 (托管分发, 不解释内容)。
    {
        let card_wildcard = format!(
            "{}/{}/agent/*/card",
            crate::zenoh_identity::KEYEXPR_ROOT,
            config.namespace
        );
        let card_subscriber = session
            .declare_subscriber(card_wildcard.clone())
            .wait()
            .map_err(|err| io::Error::other(format!("agent card 通配 sub 声明失败: {err}")))?;
        log::info!("agent card 通配 sub 已声明: {card_wildcard}");
        thread::spawn(move || {
            while let Ok(sample) = card_subscriber.recv() {
                let key = sample.key_expr().to_string();
                let Some(agent_name) = crate::agent_messaging::agent_name_from_card_key(&key)
                else {
                    continue;
                };
                let Ok(payload) = sample.payload().try_to_string() else {
                    continue;
                };
                crate::agent_messaging::card_publish(&agent_name, &payload);
            }
        });
    }

    // agent messaging Phase 3 (issue #73): 通配 sub namespace 内所有 agent inbox。
    // mailbox_deliver 按"已注册集合"过滤 — 未注册 agent 的消息不缓存, 跨主机时
    // 只有托管该 agent 的 daemon 注册过它, 天然单点归属, 无重复缓存问题。
    {
        let inbox_wildcard = format!(
            "{}/{}/agent/*/inbox",
            crate::zenoh_identity::KEYEXPR_ROOT,
            config.namespace
        );
        let inbox_subscriber = session
            .declare_subscriber(inbox_wildcard.clone())
            .wait()
            .map_err(|err| io::Error::other(format!("agent inbox 通配 sub 声明失败: {err}")))?;
        log::info!("agent inbox 通配 sub 已声明: {inbox_wildcard}");
        thread::spawn(move || {
            while let Ok(sample) = inbox_subscriber.recv() {
                let Ok(payload) = sample.payload().try_to_string() else {
                    continue;
                };
                match crate::agent_messaging::AgentMessage::parse_wire_message(&payload) {
                    Ok(message) => {
                        if !crate::agent_messaging::mailbox_deliver(&message) {
                            log::debug!(
                                "agent inbox message not cached (unregistered or duplicate): to={}",
                                message.to
                            );
                        }
                    }
                    Err(err) => {
                        log::debug!("agent inbox message parse failed: {err}");
                    }
                }
            }
        });
    }

    let _discovery = if config.discovery.enabled {
        match zenoh_runtime::lan_discovery::Responder::start(
            config.discovery.probe_listen,
            &config.namespace,
            &config.daemon_name,
            &listen_endpoints,
        ) {
            Ok(responder) => Some(responder),
            Err(err) => {
                log::warn!(
                    "Zenoh LAN discovery 监听 {} 失败: {err}; 不影响控制, 同机多实例可分别配置 [zenoh.discovery].probe_listen",
                    config.discovery.probe_listen
                );
                None
            }
        }
    } else {
        None
    };

    // 就绪 sentinel 放在 mailbox 订阅声明之后: e2e 都拿这一行判「可以投递」, 所以它必须
    // 表示「订阅已声明」而不是「router 起来了」。它之前的那几步 (queryable/通配 sub) 少一步,
    // 投递都会无匹配而被丢 (pub 无缓存, 补拉不回来)。
    log::info!(
        "zenoh router daemon ready: namespace={}, service_name(daemon_name)={}, member_id={}, alive_key={}, control_key={}, key_input_event_key={}, listen_endpoints={:?}, request_timeout_ms={}",
        config.namespace,
        config.daemon_name,
        member_id,
        alive_key,
        control_key,
        key_input_event_key,
        listen_endpoints,
        config.request_timeout_ms
    );

    let legacy_session = session.clone();
    let legacy_namespace = config.namespace.clone();
    let legacy_shell = shell.to_owned();
    let legacy_executor = executor.clone();
    let legacy_active_session_bridges = Arc::clone(&active_session_bridges);
    let legacy_control_key_for_reply = legacy_control_key.clone();
    thread::spawn(move || {
        while let Ok(query) = legacy_queryable.recv() {
            if let Err(err) = handle_daemon_control_query(
                &legacy_session,
                LEGACY_KEYEXPR_ROOT,
                &legacy_namespace,
                &legacy_shell,
                &legacy_control_key_for_reply,
                &legacy_executor,
                &legacy_active_session_bridges,
                query.dequeue(),
            ) {
                log::warn!("legacy Zenoh control query failed: {err}");
            }
        }
    });

    // SIGINT/SIGTERM 必须走优雅退出: 直接按默认处置被信号打死时,Rust 不会跑 Drop,
    // `<stem>.lock`/`<stem>.meta` 与 FIFO 就会留在运行目录里,只能等下次启动或
    // `rdog local clean` 回收。轮询式 recv 让停止信号能把主循环唤回并正常返回。
    let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    crate::daemon::install_shutdown_handlers(std::sync::Arc::clone(&shutdown))?;

    let mut channel_closed = false;
    while !shutdown.load(std::sync::atomic::Ordering::Relaxed) {
        match queryable.recv_timeout(SHUTDOWN_POLL_INTERVAL) {
            Ok(Some(query)) => handle_daemon_control_query(
                &session,
                KEYEXPR_ROOT,
                &config.namespace,
                shell,
                &control_key,
                &executor,
                &active_session_bridges,
                query.dequeue(),
            )?,
            // 只是空转一轮,回去看停止标志。
            Ok(None) => continue,
            Err(_) => {
                channel_closed = true;
                break;
            }
        }
    }

    if channel_closed {
        return Err(io::Error::other("Zenoh control queryable channel closed"));
    }

    log::info!("zenoh router daemon 收到停止信号,回收本机 fast path 生命周期文件");
    Ok(())
}

/// 停止信号轮询间隔: 决定 SIGTERM 到进程退出的最长时间(不影响请求处理延迟)。
const SHUTDOWN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

/// 独立探活和新观察连接不排在长命令后面; 业务请求仍走原来的串行 FIFO.
fn control_query_handler(
    session: &zenoh::Session,
    keyexpr_root: &'static str,
    namespace: &str,
    shell: &str,
    control_key: &str,
    executor: &SystemControlActionExecutor,
    active_session_bridges: &Arc<Mutex<HashSet<String>>>,
) -> (
    zenoh::handlers::Callback<zenoh::query::Query>,
    crate::control_diagnostics::ChannelReceiver<zenoh::query::Query>,
) {
    let (send, receive) = crate::control_diagnostics::channel(|_| true);
    let session = session.clone();
    let namespace = namespace.to_owned();
    let shell = shell.to_owned();
    let control_key = control_key.to_owned();
    let executor = executor.clone();
    let bridges = Arc::clone(active_session_bridges);
    let callback = zenoh::handlers::Callback::from(move |query: zenoh::query::Query| {
        let probe = query.payload().and_then(|payload| payload.try_to_string().ok()).is_some_and(|payload| {
            if matches!(parse_session_open_payload(&payload), Ok(Some(_))) {
                return true;
            }
            parse_session_bridge_request(&payload).ok().is_some_and(|request| {
                matches!(parse_control_line(&request.line), Ok(ControlParseResult::Control(request)) if matches!(request.command, ControlCommand::Ping))
            })
        });
        if probe {
            if let Err(err) = handle_daemon_control_query(
                &session,
                keyexpr_root,
                &namespace,
                &shell,
                &control_key,
                &executor,
                &bridges,
                query,
            ) {
                log::warn!("Zenoh control probe failed: {err}");
            }
        } else {
            send.call(query);
        }
    });
    (callback, receive)
}

/// 诊断旋钮 (RAI-564): daemon 前 N 次 `@session-open` 只建 bridge、不回 ack。
///
/// 这把「ack 丢失」做成**确定性输入**, 让回归测试能证明「绿」来自重试而不是「这轮恰好没丢」。
/// 进程启动读一次 `RDOG_DIAGNOSTIC_SKIP_SESSION_OPEN_ACKS` (默认 0 = 不生效), 每命中一次递减。
fn skip_session_open_ack() -> bool {
    static REMAINING: std::sync::OnceLock<std::sync::atomic::AtomicUsize> =
        std::sync::OnceLock::new();
    let remaining = REMAINING.get_or_init(|| {
        let skip = std::env::var("RDOG_DIAGNOSTIC_SKIP_SESSION_OPEN_ACKS")
            .ok()
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if skip > 0 {
            log::warn!(
                "仅诊断、生产请勿设置: RDOG_DIAGNOSTIC_SKIP_SESSION_OPEN_ACKS={skip}, \
                 前 {skip} 次 @session-open 只建 bridge 不回 ack (RAI-564)"
            );
        }
        std::sync::atomic::AtomicUsize::new(skip)
    });
    if remaining.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        return false;
    }
    remaining.fetch_sub(1, std::sync::atomic::Ordering::Relaxed) > 0
}

fn handle_daemon_control_query(
    session: &zenoh::Session,
    keyexpr_root: &str,
    namespace: &str,
    shell: &str,
    control_key: &str,
    executor: &SystemControlActionExecutor,
    active_session_bridges: &Arc<Mutex<HashSet<String>>>,
    query: zenoh::query::Query,
) -> io::Result<()> {
    let payload = query.payload().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Zenoh control query 缺少 payload",
        )
    })?;
    let payload = payload.try_to_string().map_err(to_io_error)?;
    if let Some(session_id) = parse_session_open_payload(payload.as_ref())? {
        // 建立订阅期间同 ID 的 open 必须等待, 不能在 bridge 尚未 ready 时先 ACK.
        let mut bridges = active_session_bridges
            .lock()
            .expect("active_session_bridges lock should work");
        if bridges.insert(session_id.clone()) {
            log::info!("zenoh session bridge open: session_id={session_id}");
            if let Err(err) = open_daemon_session_bridge(
                session,
                keyexpr_root,
                namespace,
                &session_id,
                shell,
                executor.clone(),
                Arc::clone(active_session_bridges),
            ) {
                bridges.remove(&session_id);
                return Err(err);
            }
        }
        drop(bridges);
        if skip_session_open_ack() {
            // 诊断旋钮 (RAI-564): bridge 已建好但不回 ack, 把「ack 丢失」做成确定性输入。
            log::warn!("诊断旋钮生效: session-open 不回 ack: session_id={session_id}");
            return Ok(());
        }
        query
            .reply(control_key.to_owned(), "@response 0")
            .wait()
            .map_err(to_io_error)?;
        return Ok(());
    }
    let request = parse_session_bridge_request(payload.as_ref())?;
    if let Some(response) = reject_session_channel_only_legacy_query(&request.line) {
        if let Some(session_id) = request.session_id.as_deref() {
            let outcome =
                crate::control_frames::ControlExecutionOutcome::from_response_line(response);
            publish_outcome_to_session_channel(
                session,
                keyexpr_root,
                namespace,
                session_id,
                &outcome,
            )?;
            query
                .reply(control_key.to_owned(), "@response 0")
                .wait()
                .map_err(to_io_error)?;
            return Ok(());
        }

        query
            .reply(control_key.to_owned(), response)
            .wait()
            .map_err(to_io_error)?;
        return Ok(());
    }
    // Phase F-3 (ticket 03 fix): dispatcher 必须跟 executor 共享同一 CancelRegistry,
    // 否则 `@cancel#seq` signal 找不到 in-flight seq 走 wait/computer-act 等命令。
    // 之前这里 `&CancelRegistry::new()` 每次新建临时实例, 跟 executor.cancel_registry 跨实例,
    // 导致 wait#1 register 到临时 registry 后函数返回就释放, cancel 信号收不到。
    let outcome = parse_and_execute_control_line(
        request.line.as_str(),
        shell,
        executor,
        executor.cancel_registry(),
    );

    if let Some(session_id) = request.session_id.as_deref() {
        publish_outcome_to_session_channel(session, keyexpr_root, namespace, session_id, &outcome)?;
        query
            .reply(control_key.to_owned(), "@response 0")
            .wait()
            .map_err(to_io_error)?;
    } else {
        query
            .reply(control_key.to_owned(), outcome.to_multiline_wire_payload())
            .wait()
            .map_err(to_io_error)?;
    }

    Ok(())
}

struct ZenohKeyInputEventPublisher {
    publisher: zenoh::pubsub::Publisher<'static>,
    keyexpr: String,
    namespace: String,
    daemon_name: String,
}

impl KeyInputEventSink for ZenohKeyInputEventPublisher {
    fn publish_key_event(&self, request: &KeyRequest) -> io::Result<()> {
        let payload = render_key_input_event_payload(&self.namespace, &self.daemon_name, request);
        self.publisher.put(payload).wait().map_err(to_io_error)?;
        Ok(())
    }
}

fn declare_key_input_event_publisher(
    session: &zenoh::Session,
    config: &ZenohDaemonRuntimeConfig,
) -> io::Result<Option<ZenohKeyInputEventPublisher>> {
    if !config.key_input_events.enabled {
        return Ok(None);
    }

    let keyexpr = resolve_key_input_event_keyexpr(
        &config.namespace,
        &config.daemon_name,
        &config.key_input_events,
    );
    let publisher = session
        .declare_publisher(keyexpr.clone())
        .wait()
        .map_err(to_io_error)?;

    Ok(Some(ZenohKeyInputEventPublisher {
        publisher,
        keyexpr,
        namespace: config.namespace.clone(),
        daemon_name: config.daemon_name.clone(),
    }))
}

fn resolve_key_input_event_keyexpr(
    namespace: &str,
    daemon_name: &str,
    config: &KeyInputEventsConfig,
) -> String {
    let configured = config.keyexpr.trim();
    if configured.is_empty() {
        build_key_input_key(namespace, daemon_name)
    } else {
        configured.to_owned()
    }
}

fn build_router_control_executor(
    key_input_event_publisher: Option<ZenohKeyInputEventPublisher>,
    key_delivery_backend: crate::config::KeyDeliveryBackend,
) -> SystemControlActionExecutor {
    match key_input_event_publisher {
        Some(key_input_event_publisher) => SystemControlActionExecutor::with_key_input_event_sink(
            Arc::new(key_input_event_publisher),
        )
        .with_key_delivery_backend(key_delivery_backend),
        None => {
            SystemControlActionExecutor::default().with_key_delivery_backend(key_delivery_backend)
        }
    }
}

fn render_key_input_event_payload(
    namespace: &str,
    daemon_name: &str,
    request: &KeyRequest,
) -> String {
    let member_id = crate::zenoh_identity::member_id_from_daemon_name(daemon_name);
    let key = escape_json_string(&request.key);
    let mode = render_key_mode_name(request.mode);
    let executed_at_ms = current_unix_epoch_millis();

    format!(
        "{{\"event\":\"key_input\",\"namespace\":\"{}\",\"daemon_name\":\"{}\",\"member_id\":\"{}\",\"key\":\"{key}\",\"hold_ms\":{},\"mode\":\"{mode}\",\"executed_at_ms\":{executed_at_ms}}}",
        escape_json_string(namespace),
        escape_json_string(daemon_name),
        escape_json_string(member_id),
        request.hold_ms,
    )
}

fn render_key_mode_name(mode: KeyMode) -> &'static str {
    match mode {
        KeyMode::PressRelease => "press_release",
        KeyMode::Press => "press",
        KeyMode::Release => "release",
    }
}

fn current_unix_epoch_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

fn escape_json_string(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());

    for ch in input.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\u{08}' => escaped.push_str("\\b"),
            '\u{0C}' => escaped.push_str("\\f"),
            ch if ch.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(escaped, "\\u{:04x}", ch as u32);
            }
            ch => escaped.push(ch),
        }
    }

    escaped
}

pub fn run_client_control(
    namespace: String,
    target_name: Option<String>,
    router_entrypoints: Vec<String>,
    request_timeout_ms: u64,
) -> io::Result<()> {
    let router_entrypoints = zenoh_runtime::resolve_client_connect_endpoints(
        &router_entrypoints,
        Duration::from_millis(request_timeout_ms),
        zenoh_runtime::UnixpipeClientProbe::new(Some(&namespace), target_name.as_deref()),
    )?;
    let mut session = zenoh_runtime::open_client_session(&router_entrypoints)?;
    let stdin = std::io::stdin();
    let display = ControlResponseDisplay::from_stdio();
    let save_dir = default_savefile_directory()?;
    let mut current_target = resolve_target(
        &session,
        &namespace,
        target_name.as_deref(),
        Duration::from_millis(request_timeout_ms),
    )?;
    log::info!(
        "zenoh client control target selected: service_name(daemon_name)={}, member_id={}, control_key={}, entrypoints={:?}",
        current_target.daemon_name,
        crate::zenoh_identity::member_id_from_daemon_name(&current_target.daemon_name),
        current_target.control_key,
        router_entrypoints
    );
    let mut session_bridge = build_client_session_bridge(
        &session,
        &current_target.keyexpr_root,
        &namespace,
        &current_target.control_key,
        Duration::from_millis(request_timeout_ms),
    )?;
    loop {
        let mut pty_open_line = None::<String>;

        crate::control_client_input::for_each_control_stdin_line(|line| {
            if line.trim().is_empty() {
                return Ok(ControlStdinAction::Continue);
            }

            if crate::pty_control::parse_pty_open_request(&line)?.is_some() {
                pty_open_line = Some(line);
                return Ok(ControlStdinAction::Break);
            }

            execute_remote_request_with_retry_on_timeout(
                &save_dir,
                &mut session,
                &router_entrypoints,
                &namespace,
                target_name.as_deref(),
                &line,
                Duration::from_millis(request_timeout_ms),
                &mut current_target,
                &mut session_bridge,
                display,
            )?;

            flush_tty_input_if_needed(&stdin, &line)?;
            Ok(ControlStdinAction::Continue)
        })?;

        let Some(open_line) = pty_open_line else {
            break;
        };

        if stdin.is_terminal() {
            run_client_pty_over_session_bridge_tty(&mut session_bridge, open_line, false)?;
        } else {
            return run_client_pty_over_session_bridge_owned(session_bridge, open_line, false);
        }
    }

    close_client_session_bridge(&mut session_bridge)?;

    Ok(())
}

pub fn run_client_pty_control(
    namespace: String,
    target_name: Option<String>,
    router_entrypoints: Vec<String>,
    request_timeout_ms: u64,
    open_line: String,
) -> io::Result<()> {
    let router_entrypoints = zenoh_runtime::resolve_client_connect_endpoints(
        &router_entrypoints,
        Duration::from_millis(request_timeout_ms),
        zenoh_runtime::UnixpipeClientProbe::new(Some(&namespace), target_name.as_deref()),
    )?;
    let session = zenoh_runtime::open_client_session(&router_entrypoints)?;
    let current_target = resolve_target(
        &session,
        &namespace,
        target_name.as_deref(),
        Duration::from_millis(request_timeout_ms),
    )?;
    log::info!(
        "zenoh client PTY target selected: service_name(daemon_name)={}, member_id={}, control_key={}, entrypoints={:?}",
        current_target.daemon_name,
        crate::zenoh_identity::member_id_from_daemon_name(&current_target.daemon_name),
        current_target.control_key,
        router_entrypoints
    );
    let session_bridge = build_client_session_bridge(
        &session,
        &current_target.keyexpr_root,
        &namespace,
        &current_target.control_key,
        Duration::from_millis(request_timeout_ms),
    )?;

    run_client_pty_over_session_bridge_owned(session_bridge, open_line, true)
}

/// `rdog forward` 的 Zenoh 客户端入口 (specs/rdog-port-forward-plan.md)。
pub fn run_client_forward(
    namespace: String,
    target_name: Option<String>,
    router_entrypoints: Vec<String>,
    request_timeout_ms: u64,
    options: crate::control_forward::client::ForwardClientOptions,
) -> io::Result<crate::control_forward::client::ForwardRunEnd> {
    let router_entrypoints = zenoh_runtime::resolve_client_connect_endpoints(
        &router_entrypoints,
        Duration::from_millis(request_timeout_ms),
        zenoh_runtime::UnixpipeClientProbe::new(Some(&namespace), target_name.as_deref()),
    )?;
    let session = zenoh_runtime::open_client_session(&router_entrypoints)?;
    let current_target = resolve_target(
        &session,
        &namespace,
        target_name.as_deref(),
        Duration::from_millis(request_timeout_ms),
    )?;
    log::info!(
        "zenoh client forward target selected: service_name(daemon_name)={}, member_id={}, control_key={}, entrypoints={:?}",
        current_target.daemon_name,
        crate::zenoh_identity::member_id_from_daemon_name(&current_target.daemon_name),
        current_target.control_key,
        router_entrypoints
    );
    let session_bridge = build_client_session_bridge(
        &session,
        &current_target.keyexpr_root,
        &namespace,
        &current_target.control_key,
        Duration::from_millis(request_timeout_ms),
    )?;

    run_client_forward_over_session_bridge(session_bridge, options)
}

pub fn run_client_pty_attach(
    namespace: String,
    target_name: Option<String>,
    router_entrypoints: Vec<String>,
    request_timeout_ms: u64,
    attach_line: String,
) -> io::Result<()> {
    let router_entrypoints = zenoh_runtime::resolve_client_connect_endpoints(
        &router_entrypoints,
        Duration::from_millis(request_timeout_ms),
        zenoh_runtime::UnixpipeClientProbe::new(Some(&namespace), target_name.as_deref()),
    )?;
    let session = zenoh_runtime::open_client_session(&router_entrypoints)?;
    let current_target = resolve_target(
        &session,
        &namespace,
        target_name.as_deref(),
        Duration::from_millis(request_timeout_ms),
    )?;
    let session_bridge = build_client_session_bridge(
        &session,
        &current_target.keyexpr_root,
        &namespace,
        &current_target.control_key,
        Duration::from_millis(request_timeout_ms),
    )?;
    run_client_pty_attach_over_session_bridge_owned(session_bridge, attach_line, true)
}

/// 一次性发送多条 line-control,并把每条 line 的结果 frames 原样返回给调用方。
///
/// `rdog control <target> @<line>` 和 `rdog ui-script run` 都需要拿到
/// `@response` / `@savefile` 等 frames。调用方再决定打印到 stdout、
/// 保存到 `rdog_downloads` 还是写入 UI script run 目录。
/// 多行 one-shot 的一次执行结果。
///
/// 失败不再折叠成一个 `Err`: 超时发生在第几条、此前已经收到几帧, 是读日志的人唯一能
/// 用来区分「daemon 回了空结果」与「客户端在第 N 条上没等到应答」的依据 (RAI-579)。
pub struct ControlLinesOutcome {
    /// 已经完整收到的每一行的帧 (顺序与输入一致, 只到失败那条之前)。
    pub line_frames: Vec<Vec<ControlFrame>>,
    /// `None` = 全部成功。
    pub failure: Option<ControlLinesFailure>,
}

pub struct ControlLinesFailure {
    /// 失败发生在第几条 (从 0 起); 还没发出第一条时也是 0。
    pub line_index: usize,
    /// 这一组一共几条。
    pub total_lines: usize,
    /// 是否已经发出过至少一条请求 —— 区分「连不上/解析不到目标」与「中途超时」。
    pub dispatched_any: bool,
    pub cause: io::Error,
}

fn failed_before_any_line(total_lines: usize, cause: io::Error) -> ControlLinesOutcome {
    ControlLinesOutcome {
        line_frames: Vec::new(),
        failure: Some(ControlLinesFailure {
            line_index: 0,
            total_lines,
            dispatched_any: false,
            cause,
        }),
    }
}

pub fn send_control_lines_collect_frames(
    namespace: Option<String>,
    target_name: Option<String>,
    router_entrypoints: Vec<String>,
    request_timeout_ms: u64,
    lines: &[String],
) -> ControlLinesOutcome {
    if lines.is_empty() {
        return ControlLinesOutcome {
            line_frames: Vec::new(),
            failure: None,
        };
    }
    let total_lines = lines.len();
    let namespace = match crate::zenoh_identity::resolve_namespace(
        namespace.as_deref(),
        target_name.as_deref(),
    ) {
        Ok(namespace) => namespace,
        Err(err) => return failed_before_any_line(total_lines, err),
    };
    let router_entrypoints = match zenoh_runtime::resolve_client_connect_endpoints(
        &router_entrypoints,
        Duration::from_millis(request_timeout_ms),
        zenoh_runtime::UnixpipeClientProbe::new(Some(&namespace), target_name.as_deref()),
    ) {
        Ok(endpoints) => endpoints,
        Err(err) => return failed_before_any_line(total_lines, err),
    };
    let session = match zenoh_runtime::open_client_session(&router_entrypoints) {
        Ok(session) => session,
        Err(err) => return failed_before_any_line(total_lines, err),
    };
    let current_target = match resolve_target(
        &session,
        &namespace,
        target_name.as_deref(),
        Duration::from_millis(request_timeout_ms),
    ) {
        Ok(target) => target,
        Err(err) => return failed_before_any_line(total_lines, err),
    };
    let mut session_bridge = match build_client_session_bridge(
        &session,
        &current_target.keyexpr_root,
        &namespace,
        &current_target.control_key,
        Duration::from_millis(request_timeout_ms),
    ) {
        Ok(bridge) => bridge,
        Err(err) => return failed_before_any_line(total_lines, err),
    };
    let timeout = Duration::from_millis(request_timeout_ms);
    let mut line_frames: Vec<Vec<ControlFrame>> = Vec::with_capacity(total_lines);
    let mut failure = None;

    for (idx, line) in lines.iter().enumerate() {
        let failure_reason = match execute_remote_request(
            &session,
            &current_target.control_key,
            line,
            timeout,
            &mut session_bridge,
        ) {
            Ok(response) => match ControlFrame::parse_inbound_result_payload(response.as_str()) {
                Ok(frames) => {
                    line_frames.push(frames);
                    None
                }
                Err(err) => Some(err),
            },
            Err(err) => {
                log::warn!("zenoh control multi-line request failed at line index {idx}: {err}");
                Some(err)
            }
        };
        if let Some(cause) = failure_reason {
            failure = Some(ControlLinesFailure {
                line_index: idx,
                total_lines,
                dispatched_any: true,
                cause,
            });
            break;
        }
    }

    // best-effort close: 上面 `failure` 已经是请求侧结果,关闭失败不掩盖它
    let _ = close_client_session_bridge(&mut session_bridge);

    ControlLinesOutcome {
        line_frames,
        failure,
    }
}

/// 单行 line-control 入口,保留 retry-on-timeout 行为不变(用于 `--pty-close` 风格调用)。
///
/// 它故意不走多行 collect 路径,而是保留 `execute_remote_request_with_retry_on_timeout`
/// 旧的 retry-on-timeout 行为,避免改动既有 PTY 关闭/分离的稳定契约。
pub fn send_single_control_line(
    namespace: Option<String>,
    target_name: Option<String>,
    router_entrypoints: Vec<String>,
    request_timeout_ms: u64,
    line: &str,
) -> io::Result<()> {
    let namespace =
        crate::zenoh_identity::resolve_namespace(namespace.as_deref(), target_name.as_deref())?;
    let router_entrypoints = zenoh_runtime::resolve_client_connect_endpoints(
        &router_entrypoints,
        Duration::from_millis(request_timeout_ms),
        zenoh_runtime::UnixpipeClientProbe::new(Some(&namespace), target_name.as_deref()),
    )?;
    let mut session = zenoh_runtime::open_client_session(&router_entrypoints)?;
    let mut current_target = resolve_target(
        &session,
        &namespace,
        target_name.as_deref(),
        Duration::from_millis(request_timeout_ms),
    )?;
    let mut session_bridge = build_client_session_bridge(
        &session,
        &current_target.keyexpr_root,
        &namespace,
        &current_target.control_key,
        Duration::from_millis(request_timeout_ms),
    )?;
    execute_remote_request_with_retry_on_timeout(
        &default_savefile_directory()?,
        &mut session,
        &router_entrypoints,
        &namespace,
        target_name.as_deref(),
        line,
        Duration::from_millis(request_timeout_ms),
        &mut current_target,
        &mut session_bridge,
        ControlResponseDisplay::from_stdio(),
    )
}

/// legacy queryable 只保留简单兼容请求。
///
/// `@screenshot`、PTY、GUI 语义控制和 `@savefile` 都可能产生多 frame、
/// lifecycle frame 或文件传输语义,必须走 session channel。
/// 这里在执行前拦截,避免 legacy query/reply 继续成为第二条富能力主路径。
fn reject_session_channel_only_legacy_query(line: &str) -> Option<String> {
    let Ok(ControlParseResult::Control(request)) = parse_control_line(line) else {
        return None;
    };

    if !is_session_channel_only_command(&request.command) {
        return None;
    }

    Some(render_protocol_error_response(
        request.request_id,
        78,
        "Zenoh legacy queryable path only supports simple compatibility requests; @bootstrap and rich control must use session channel to-daemon/to-control",
    ))
}

fn is_session_channel_only_command(command: &ControlCommand) -> bool {
    matches!(
        command,
        ControlCommand::PtyOpen(_)
            | ControlCommand::PtyClose(_)
            | ControlCommand::PtyDetach(_)
            | ControlCommand::PtyAttach(_)
            | ControlCommand::Screenshot(_)
            | ControlCommand::Observe(_)
            | ControlCommand::MouseMove(_)
            | ControlCommand::MouseButton(_)
            | ControlCommand::Click(_)
            | ControlCommand::Drag(_)
            | ControlCommand::Wheel(_)
            | ControlCommand::AxTree(_)
            | ControlCommand::AxFind(_)
            | ControlCommand::AxGet(_)
            | ControlCommand::AxFocus(_)
            | ControlCommand::AxScroll(_)
            | ControlCommand::AxAction(_)
            | ControlCommand::AxPress(_)
            | ControlCommand::AxSetValue(_)
            | ControlCommand::TypeText(_)
            | ControlCommand::WindowFind(_)
            | ControlCommand::WindowActivate(_)
            | ControlCommand::WindowClose(_)
            | ControlCommand::WebFind(_)
            | ControlCommand::WebAct(_)
            | ControlCommand::GuiBench(_)
            | ControlCommand::Bootstrap(_)
            | ControlCommand::SaveFile(_)
    )
}

fn publish_outcome_to_session_channel(
    session: &zenoh::Session,
    keyexpr_root: &str,
    namespace: &str,
    session_id: &str,
    outcome: &crate::control_frames::ControlExecutionOutcome,
) -> io::Result<()> {
    let keyexpr = build_session_to_control_key_with_root(keyexpr_root, namespace, session_id);
    let publisher = session
        .declare_publisher(keyexpr)
        .wait()
        .map_err(to_io_error)?;
    let session_core = ControlPeerSession::new(session_id);
    let mut publisher = publisher;
    session_core.dispatch_outcome_ref(outcome, &mut publisher)?;

    Ok(())
}

fn execute_remote_request_with_retry_on_timeout(
    save_dir: &std::path::Path,
    session: &mut zenoh::Session,
    router_entrypoints: &[String],
    namespace: &str,
    target_name: Option<&str>,
    line: &str,
    timeout: Duration,
    current_target: &mut ResolvedTarget,
    session_bridge: &mut ZenohClientSessionBridge,
    display: ControlResponseDisplay,
) -> io::Result<()> {
    match execute_remote_request(
        session,
        &current_target.control_key,
        line,
        timeout,
        session_bridge,
    ) {
        Ok(response) => handle_reply_payload(response.as_str(), save_dir, display),
        Err(err) if err.kind() == io::ErrorKind::TimedOut => {
            log::warn!(
                "zenoh control request timed out for service_name(daemon_name)={}, retrying after re-resolve",
                current_target.daemon_name
            );

            *session = zenoh_runtime::open_client_session(router_entrypoints)?;
            let refreshed_target = resolve_target(session, namespace, target_name, timeout)?;
            log_target_if_changed(current_target, &refreshed_target);
            *session_bridge = build_client_session_bridge(
                session,
                &refreshed_target.keyexpr_root,
                namespace,
                &refreshed_target.control_key,
                timeout,
            )?;
            let response = execute_remote_request(
                session,
                &refreshed_target.control_key,
                line,
                timeout,
                session_bridge,
            )?;
            *current_target = refreshed_target;
            handle_reply_payload(response.as_str(), save_dir, display)
        }
        Err(err) => Err(err),
    }
}

fn handle_reply_payload(
    payload: &str,
    save_dir: &std::path::Path,
    display: ControlResponseDisplay,
) -> io::Result<()> {
    let frames = ControlFrame::parse_inbound_result_payload(payload)?;
    let mut stdout = std::io::stdout();

    for frame in frames {
        route_line_control_result_frame(frame, &mut stdout, display, |frame| {
            frame.save_to_directory(save_dir)
        })?;
    }

    Ok(())
}

fn to_io_error(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

#[cfg(windows)]
fn flush_windows_console_input_buffer() -> io::Result<()> {
    // ------------------------------------------------------------
    // Windows 没有 Unix `tcflush(TCIFLUSH)` 这条 API。
    // 这里改为直接清掉当前控制台输入队列,避免同机 `@key`
    // 把注入字符再次回灌进 `rdog control` 自己的下一次读行。
    // ------------------------------------------------------------
    let stdin_handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };

    flush_windows_console_input_buffer_with_handle(
        stdin_handle,
        |handle| unsafe {
            let mut mode = 0;
            GetConsoleMode(handle, &mut mode) != 0
        },
        |handle| unsafe { FlushConsoleInputBuffer(handle) != 0 },
    )
    .map(|_| ())
}

#[cfg(windows)]
fn flush_windows_console_input_buffer_with_handle<FMode, FFlush>(
    stdin_handle: HANDLE,
    is_console_handle: FMode,
    flush_input_buffer: FFlush,
) -> io::Result<bool>
where
    FMode: FnOnce(HANDLE) -> bool,
    FFlush: FnOnce(HANDLE) -> bool,
{
    // ------------------------------------------------------------
    // 先把“根本不是控制台输入句柄”的路径排除掉。
    // 这样不会误伤被 pipe/重定向接入的 stdin 场景。
    // ------------------------------------------------------------
    if stdin_handle.is_null() || stdin_handle == INVALID_HANDLE_VALUE {
        return Ok(false);
    }

    if !is_console_handle(stdin_handle) {
        return Ok(false);
    }

    if flush_input_buffer(stdin_handle) {
        return Ok(true);
    }

    let err = io::Error::last_os_error();
    if err.raw_os_error().is_some() {
        Err(err)
    } else {
        Err(io::Error::other(
            "failed to flush Windows console input buffer",
        ))
    }
}

fn flush_tty_input_if_needed(stdin: &Stdin, line: &str) -> io::Result<()> {
    if !stdin.is_terminal() || !should_flush_tty_input_after_request(line) {
        return Ok(());
    }

    #[cfg(unix)]
    {
        tcflush(stdin.as_raw_fd(), TCIFLUSH)?;
    }

    #[cfg(windows)]
    {
        flush_windows_console_input_buffer()?;
    }

    Ok(())
}

fn should_flush_tty_input_after_request(line: &str) -> bool {
    matches!(
        crate::control_protocol::parse_control_line(line),
        Ok(crate::control_protocol::ControlParseResult::Control(
            crate::control_protocol::ControlRequest {
                command: crate::control_protocol::ControlCommand::Key(_),
                ..
            }
        ))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BusyWorker {
        cancel: crate::cancellation::CancellationToken,
        thread: Option<thread::JoinHandle<()>>,
        marker: std::path::PathBuf,
    }

    impl Drop for BusyWorker {
        fn drop(&mut self) {
            // 先 signal 再 join, 断言失败也不遗留长等待或污染诊断计数.
            self.cancel.signal();
            if let Some(worker) = self.thread.take() {
                let _ = worker.join();
            }
            let _ = std::fs::remove_file(&self.marker);
        }
    }

    #[test]
    fn diagnostic_ping_should_bypass_busy_query_worker_and_preserve_queue() {
        let _lock = crate::control_diagnostics::TEST_LOCK.lock().unwrap();
        // 仅使用本 session 的本地投递, 不发现或连接其他任务的 router/daemon.
        let mut config = zenoh::Config::default();
        config.insert_json5("mode", "\"peer\"").unwrap();
        config
            .insert_json5("scouting/multicast/enabled", "false")
            .unwrap();
        config.insert_json5("listen/endpoints", "[]").unwrap();
        let session = zenoh::open(config).wait().unwrap();
        let key = format!("rdog-test/{}", uuid::Uuid::new_v4());
        let marker = std::env::temp_dir().join(format!("rdog-busy-{}", uuid::Uuid::new_v4()));
        #[cfg(windows)]
        let (shell, script) = (
            "powershell.exe",
            format!(
                "[IO.File]::WriteAllText('{}','ready'); Start-Sleep -Seconds 30",
                marker.to_string_lossy().replace('\'', "''")
            ),
        );
        #[cfg(not(windows))]
        let (shell, script) = (
            "/bin/sh",
            format!(
                "printf ready > '{}'; sleep 30",
                marker.to_string_lossy().replace('\'', "'\\''")
            ),
        );
        let executor = SystemControlActionExecutor::default();
        let bridges = Arc::new(Mutex::new(HashSet::new()));
        let queryable = session
            .declare_queryable(key.clone())
            .complete(true)
            .with(control_query_handler(
                &session,
                KEYEXPR_ROOT,
                "isolated-test",
                shell,
                &key,
                &executor,
                &bridges,
            ))
            .wait()
            .unwrap();
        let first = session
            .get(key.clone())
            .payload(format!("@cmd#1:{script}"))
            .timeout(Duration::from_secs(20))
            .wait()
            .unwrap();
        let request = queryable
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        let worker_session = session.clone();
        let worker_key = key.clone();
        let worker_executor = executor.clone();
        let worker_bridges = Arc::clone(&bridges);
        let worker_shell = shell.to_owned();
        let cancel = executor.cancel_registry().register(1);
        let worker = thread::spawn(move || {
            handle_daemon_control_query(
                &worker_session,
                KEYEXPR_ROOT,
                "isolated-test",
                &worker_shell,
                &worker_key,
                &worker_executor,
                &worker_bridges,
                request.dequeue(),
            )
            .unwrap()
        });
        let mut worker = BusyWorker {
            cancel,
            thread: Some(worker),
            marker: marker.clone(),
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !marker.exists() {
            assert!(std::time::Instant::now() < deadline, "worker 未进入执行");
            thread::sleep(Duration::from_millis(10));
        }
        let second = session
            .get(key.clone())
            .payload("@wait#2:{duration_ms:0}")
            .timeout(Duration::from_secs(15))
            .wait()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while queryable.handler().is_empty() {
            assert!(std::time::Instant::now() < deadline, "业务请求未入队");
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(20));
        let ping = session
            .get(key.clone())
            .payload("@ping#3")
            .timeout(Duration::from_secs(2))
            .wait()
            .unwrap();
        let reply = ping.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        let reply = reply.result().unwrap().payload().try_to_string().unwrap();
        let value: serde_json::Value =
            serde_json::from_str(reply.strip_prefix("@response ").unwrap()).unwrap();
        let control = value
            .get("control")
            .or_else(|| value.get("value").and_then(|v| v.get("control")))
            .unwrap()
            .clone();
        #[cfg(windows)]
        {
            // 真正的新观察连接也必须能在旧 query worker 忙时建立并完成探活.
            let observer_id = format!("observer-{}", uuid::Uuid::new_v4());
            let to_control =
                build_session_to_control_key_with_root(KEYEXPR_ROOT, "isolated-test", &observer_id);
            let replies = session.declare_subscriber(to_control).wait().unwrap();
            let open = session
                .get(key.clone())
                .payload(self::session_payload::render_session_open_payload(
                    &observer_id,
                ))
                .timeout(Duration::from_secs(2))
                .wait()
                .unwrap();
            open.recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap()
                .result()
                .unwrap();
            assert!(bridges.lock().unwrap().contains(&observer_id));
            let to_daemon = crate::zenoh_identity::build_session_to_daemon_key_with_root(
                KEYEXPR_ROOT,
                "isolated-test",
                &observer_id,
            );
            session.put(to_daemon.clone(), "@ping#4").wait().unwrap();
            let response = replies
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap();
            let text = response.payload().try_to_string().unwrap();
            let observer: serde_json::Value =
                serde_json::from_str(text.strip_prefix("@response ").unwrap()).unwrap();
            assert_eq!(observer["id"], 4);
            session
                .put(
                    to_daemon,
                    self::session_payload::render_session_close_payload(&observer_id),
                )
                .wait()
                .unwrap();
            replies
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap();
            assert!(!bridges.lock().unwrap().contains(&observer_id));
        }
        // 先恢复本测试的 worker, 再断言结果, 失败也不留下长等待.
        worker.cancel.signal();
        worker.thread.take().unwrap().join().unwrap();
        first.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        let queued = queryable
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        handle_daemon_control_query(
            &session,
            KEYEXPR_ROOT,
            "isolated-test",
            "unused",
            &key,
            &executor,
            &bridges,
            queued.dequeue(),
        )
        .unwrap();
        second
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert_eq!(value["id"], 3);
        assert_eq!(control["busy"], true);
        assert!(control["active_requests"].as_u64().unwrap() >= 1);
        assert!(control["queued_requests"].as_u64().unwrap() >= 1);
        assert!(control["oldest_queued_ms"].as_u64().unwrap() >= 1);
        assert_eq!(crate::control_diagnostics::snapshot()["queued_requests"], 0);
    }

    #[test]
    fn key_request_should_trigger_tty_flush_guard() {
        assert!(should_flush_tty_input_after_request(r#"@key:"2""#));
        assert!(should_flush_tty_input_after_request(
            r#"@key#7:{key:"right-option",hold_ms:200,mode:"press_release"}"#
        ));
    }

    #[test]
    fn non_key_request_should_not_trigger_tty_flush_guard() {
        assert!(!should_flush_tty_input_after_request("@ping"));
        assert!(!should_flush_tty_input_after_request(
            r#"@cmd:"printf READY""#
        ));
        assert!(!should_flush_tty_input_after_request("printf READY"));
    }

    #[test]
    fn key_input_event_key_should_default_to_identity_hierarchy() {
        let keyexpr = resolve_key_input_event_keyexpr(
            "lab",
            "mini-a.lab",
            &KeyInputEventsConfig {
                enabled: true,
                keyexpr: String::new(),
            },
        );

        assert_eq!(
            keyexpr,
            "rdog/lab/daemon/mini-a.lab/member/mini-a.lab/keyinput"
        );
    }

    #[test]
    fn key_input_event_payload_should_include_request_and_source_fields() {
        let payload = render_key_input_event_payload(
            "lab",
            "mini-a.lab",
            &KeyRequest::legacy("F11", 200, KeyMode::PressRelease),
        );

        assert!(payload.contains(r#""event":"key_input""#));
        assert!(payload.contains(r#""namespace":"lab""#));
        assert!(payload.contains(r#""daemon_name":"mini-a.lab""#));
        assert!(payload.contains(r#""member_id":"mini-a.lab""#));
        assert!(payload.contains(r#""key":"F11""#));
        assert!(payload.contains(r#""hold_ms":200"#));
        assert!(payload.contains(r#""mode":"press_release""#));
        assert!(
            payload.contains(r#""executed_at_ms":"#) || payload.contains(r#""executed_at_ms":0"#)
        );
    }

    #[test]
    fn legacy_queryable_should_reject_rich_screenshot_requests() {
        let response = reject_session_channel_only_legacy_query(r#"@screenshot#7:{display:"all"}"#)
            .expect("rich screenshot should be rejected");

        assert!(response.contains(r#""id":7"#));
        assert!(response.contains(r#""code":78"#));
        assert!(response.contains("session channel"));
    }

    #[test]
    fn legacy_queryable_should_reject_bootstrap_requests() {
        for line in [
            "@bootstrap#9",
            r#"@bootstrap#10:{mode:"basic"}"#,
            r#"@bootstrap#11:{mode:"gui",observe:{mode:"window"}}"#,
        ] {
            let response = reject_session_channel_only_legacy_query(line)
                .expect("bootstrap should be session-channel-only");

            assert!(response.contains(r#""code":78"#));
            assert!(response.contains("session channel"));
        }
    }

    #[test]
    fn legacy_queryable_should_allow_simple_compatibility_requests() {
        assert!(reject_session_channel_only_legacy_query("@ping").is_none());
        assert!(reject_session_channel_only_legacy_query("@capabilities#1").is_none());
        assert!(reject_session_channel_only_legacy_query(r#"@cmd#42:"printf READY""#).is_none());
        assert!(reject_session_channel_only_legacy_query("printf READY").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_console_flush_helper_should_skip_invalid_handle() {
        let flushed = flush_windows_console_input_buffer_with_handle(
            INVALID_HANDLE_VALUE,
            |_| panic!("invalid handle should not probe console mode"),
            |_| panic!("invalid handle should not flush input buffer"),
        )
        .expect("invalid handle should be ignored");

        assert!(!flushed);
    }

    #[cfg(windows)]
    #[test]
    fn windows_console_flush_helper_should_skip_non_console_handle() {
        let fake_handle = 1 as HANDLE;
        let flushed = flush_windows_console_input_buffer_with_handle(
            fake_handle,
            |_| false,
            |_| panic!("non-console handle should not flush input buffer"),
        )
        .expect("non-console handle should be ignored");

        assert!(!flushed);
    }

    #[cfg(windows)]
    #[test]
    fn windows_console_flush_helper_should_flush_console_handle() {
        let fake_handle = 1 as HANDLE;
        let flushed = flush_windows_console_input_buffer_with_handle(
            fake_handle,
            |observed| {
                assert_eq!(observed, fake_handle);
                true
            },
            |observed| {
                assert_eq!(observed, fake_handle);
                true
            },
        )
        .expect("console handle should flush successfully");

        assert!(flushed);
    }
}
