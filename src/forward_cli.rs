//! `rdog forward` 的 CLI 层 (specs/rdog-port-forward-plan.md)。

use std::{
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    control_forward::{
        client::{
            bind_listener, read_snapshots, request_close, ForwardClientIo, ForwardClientOptions,
            ForwardGroup, ForwardRunEnd, GroupMember, SNAPSHOT_INTERVAL,
        },
        ForwardEndpoint, DEFAULT_TTL, MAX_TTL, MIN_TTL,
    },
    control_frames::ForwardReadyFrame,
    control_invocation::ControlInvocation,
    control_transport::ControlTransport,
};

/// TCP 读侧的轮询间隔 (见 `run_over_tcp` 的说明)。
const FORWARD_READ_POLL: Duration = Duration::from_millis(250);
const MAX_GROUP_MAPPINGS: usize = 8;
const GROUP_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const GROUP_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const GROUP_POLL: Duration = Duration::from_millis(20);

pub(crate) struct ForwardArgs {
    pub(crate) transport: Option<crate::input::Transport>,
    pub(crate) url: Option<String>,
    pub(crate) namespace: Option<String>,
    pub(crate) target_name: Option<String>,
    pub(crate) entry_point: Vec<String>,
    pub(crate) listen: Option<String>,
    pub(crate) mappings: Vec<String>,
    pub(crate) ttl: Option<String>,
    pub(crate) allow_remote_host: bool,
    pub(crate) json: bool,
    pub(crate) list: bool,
    pub(crate) close: Option<String>,
    /// `TARGET [LOCAL] [REMOTE]`
    pub(crate) positional: Vec<String>,
}

pub(crate) fn run(mut args: ForwardArgs) -> Result<(), String> {
    if args.list {
        if !args.positional.is_empty() || !args.mappings.is_empty() || args.close.is_some() {
            return Err("`--list` 不接受目标或其它参数".to_owned());
        }
        return list_forwards(args.json);
    }

    if let Some(forward_id) = args.close.as_deref() {
        if !args.positional.is_empty() || !args.mappings.is_empty() {
            return Err("`--close` 不接受目标或其它参数".to_owned());
        }
        return close_forward(forward_id, args.json);
    }

    let ttl = parse_ttl(args.ttl.as_deref())?;
    if !args.mappings.is_empty() {
        let [target] = args.positional.as_slice() else {
            return Err("`--map` requires TARGET without positional LOCAL or REMOTE".to_owned());
        };
        if args.listen.is_some() {
            return Err("`--listen` cannot be used with `--map`".to_owned());
        }
        let target = target.clone();
        let mappings = parse_mappings(&args.mappings)?;
        let invocation = resolve_invocation(&target, &mut args)?;
        let end = run_group(invocation, &target, mappings, ttl, &args)?;
        return finish(end, args.json);
    }

    let (target, local, remote) = split_positional(&args.positional)?;
    let local = match args.listen.as_deref() {
        Some(listen) => ForwardEndpoint::parse(listen).map_err(|err| err.to_string())?,
        None => local,
    };
    let listen = local.resolve().map_err(|err| err.to_string())?;
    if !listen.ip().is_loopback() && args.listen.is_none() {
        return Err(format!(
            "非 loopback 监听地址 {listen} 必须通过 `--listen` 显式指定"
        ));
    }

    let invocation = resolve_invocation(&target, &mut args)?;
    let options = ForwardClientOptions {
        target_label: target,
        listen,
        remote,
        ttl,
        allow_non_loopback_dial: args.allow_remote_host,
        json: args.json,
        group: None,
    };

    finish(run_invocation(invocation, options)?, args.json)
}

fn resolve_invocation(target: &str, args: &mut ForwardArgs) -> Result<ControlInvocation, String> {
    let invocation = crate::control_invocation::resolve_control_invocation(
        args.transport,
        args.url.take(),
        args.namespace.take(),
        args.target_name.take(),
        std::mem::take(&mut args.entry_point),
        split_target_for_invocation(target),
    )?;
    Ok(match args.transport {
        Some(_) => invocation,
        None => crate::control_invocation::promote_loopback_tcp(invocation),
    })
}

fn run_invocation(
    invocation: ControlInvocation,
    options: ForwardClientOptions,
) -> Result<ForwardRunEnd, String> {
    match invocation {
        ControlInvocation::Tcp { host, port } => run_over_tcp(&host, &port, options),
        ControlInvocation::WebSocket { url } => run_over_websocket(&url, options),
        ControlInvocation::Zenoh {
            namespace,
            target_name,
            entry_point,
        } => run_over_zenoh(namespace, target_name, entry_point, options),
        ControlInvocation::ZenohLocal { namespace } => {
            run_over_zenoh(namespace, None, Vec::new(), options)
        }
    }
}

fn finish(result: ForwardRunEnd, json: bool) -> Result<(), String> {
    if result.is_error() {
        return Err(format!("forward 结束: {}", result.describe()));
    }
    if !json {
        println!("forward 结束: {}", result.describe());
    }
    Ok(())
}

struct Mapping {
    listen: SocketAddr,
    remote: ForwardEndpoint,
}

fn parse_mappings(values: &[String]) -> Result<Vec<Mapping>, String> {
    if values.len() > MAX_GROUP_MAPPINGS {
        return Err(format!(
            "`--map` accepts at most {MAX_GROUP_MAPPINGS} mappings"
        ));
    }
    let mut mappings: Vec<Mapping> = Vec::with_capacity(values.len());
    for value in values {
        let invalid = || {
            format!("invalid mapping {value:?}: expected LOCAL_PORT=REMOTE_HOST:PORT or LOCAL_PORT=PORT")
        };
        let (local, remote) = value.split_once('=').ok_or_else(invalid)?;
        let local = local
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0 && local.bytes().all(|byte| byte.is_ascii_digit()))
            .ok_or_else(invalid)?;
        let listen = SocketAddr::from((Ipv4Addr::LOCALHOST, local));
        if mappings.iter().any(|mapping| mapping.listen == listen) {
            return Err(format!("duplicate local port in `--map`: {local}"));
        }
        if remote.contains(['=', '/']) || remote.chars().any(char::is_whitespace) {
            return Err(invalid());
        }
        let remote =
            ForwardEndpoint::parse(remote).map_err(|err| format!("{}: {err}", invalid()))?;
        mappings.push(Mapping { listen, remote });
    }
    Ok(mappings)
}

fn run_group(
    invocation: ControlInvocation,
    target: &str,
    mappings: Vec<Mapping>,
    ttl: Duration,
    args: &ForwardArgs,
) -> Result<ForwardRunEnd, String> {
    let group = Arc::new(ForwardGroup::new(mappings.len()));
    let interrupt = Arc::new(AtomicBool::new(false));
    crate::daemon::install_shutdown_handlers(Arc::clone(&interrupt))
        .map_err(|err| err.to_string())?;
    let listeners = mappings
        .iter()
        .map(|mapping| bind_listener(mapping.listen).map_err(|err| render_client_error(&err)))
        .collect::<Result<Vec<_>, _>>()?;
    let mut workers = Vec::with_capacity(mappings.len());
    for (index, (mapping, listener)) in mappings.into_iter().zip(listeners).enumerate() {
        let worker_group = Arc::clone(&group);
        let invocation = invocation.clone();
        let listen = mapping.listen;
        let options = ForwardClientOptions {
            target_label: target.to_owned(),
            listen,
            remote: mapping.remote,
            ttl,
            allow_non_loopback_dial: args.allow_remote_host,
            json: args.json,
            group: Some(GroupMember {
                listener,
                group: Arc::clone(&group),
                index,
            }),
        };
        match thread::Builder::new()
            .name(format!("rdog-forward-map-{index}"))
            .spawn(move || {
                if let Err(err) = run_invocation(invocation, options) {
                    worker_group.stop(Err(format!("forward group member {listen}: {err}")));
                }
            }) {
            Ok(worker) => workers.push(worker),
            Err(err) => {
                group.stop(Err(format!(
                    "cannot start forward group member {listen}: {err}"
                )));
                break;
            }
        }
    }

    let deadline = Instant::now() + GROUP_STARTUP_TIMEOUT;
    let mut next_sample = None;
    let result = loop {
        if interrupt.load(Ordering::SeqCst) || group.close_requested() {
            group.stop(Ok(ForwardRunEnd::Requested {
                reason: "client_close",
            }));
        }
        if workers.iter().any(thread::JoinHandle::is_finished) {
            group.stop(Err("forward group worker exited unexpectedly".to_owned()));
        }
        if let Some(outcome) = group.outcome() {
            break outcome;
        }
        if let Some(next) = next_sample {
            if Instant::now() >= next {
                if let Err(err) = group.sample() {
                    log::warn!("cannot update forward group snapshot: {err}");
                }
                next_sample = Some(Instant::now() + SNAPSHOT_INTERVAL);
            }
        } else {
            if Instant::now() >= deadline {
                group.stop(Err("forward group startup timed out".to_owned()));
            } else if let Some(ready) = group.start_if_ready() {
                if let Err(err) = print_group_receipt(&group.id, target, &ready, args) {
                    group.stop(Err(format!("cannot write forward group receipt: {err}")));
                }
                next_sample = Some(Instant::now() + SNAPSHOT_INTERVAL);
            }
        }
        thread::sleep(GROUP_POLL);
    };

    group.remove_snapshot();
    let deadline = Instant::now() + GROUP_SHUTDOWN_TIMEOUT;
    while workers.iter().any(|worker| !worker.is_finished()) && Instant::now() < deadline {
        thread::sleep(GROUP_POLL);
    }
    if workers.iter().any(|worker| !worker.is_finished()) {
        return result.and(Err("forward group shutdown timed out".to_owned()));
    }
    for worker in workers {
        let _ = worker.join();
    }
    result
}

fn print_group_receipt(
    group_id: &str,
    target: &str,
    members: &[ForwardReadyFrame],
    args: &ForwardArgs,
) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    if args.json {
        let forwards = members
            .iter()
            .map(|ready| {
                serde_json::json!({
                    "forward_id": ready.forward_id,
                    "listen": ready.listen,
                    "remote": ready.remote,
                    "ttl_ms": ready.ttl_ms,
                    "exposed": false,
                    "dial_policy": ready.dial_policy,
                    "client_declared": args.allow_remote_host,
                })
            })
            .collect::<Vec<_>>();
        return writeln!(
            stdout,
            "{}",
            serde_json::json!({"ok": true, "group_id": group_id, "target": target, "forwards": forwards})
        );
    }
    writeln!(
        stdout,
        "forward group ready via {target} (group_id={group_id}, {} mappings)",
        members.len()
    )?;
    for ready in members {
        writeln!(
            stdout,
            "  {} -> {} (forward_id={}, ttl={}s, dial_policy={})",
            ready.listen,
            ready.remote,
            ready.forward_id,
            ready.ttl_ms / 1000,
            ready.dial_policy
        )?;
    }
    writeln!(
        stdout,
        "ctrl-c 或 `rdog forward --close {group_id}` (也可用任一成员 ID) 结束整组"
    )
}

fn run_over_tcp(
    host: &str,
    port: &str,
    options: ForwardClientOptions,
) -> Result<ForwardRunEnd, String> {
    let port = crate::control_invocation::parse_port(port).map_err(|err| err.to_string())?;
    let mut transport =
        ControlTransport::connect_tcp_with_retry(host, port).map_err(|err| err.to_string())?;
    // 读侧 250ms 轮询: 收尾时主线程要能把阻塞在 read 上的线程叫醒, 同时让
    // `@forward-ready` 的等待有可判的超时。行读取状态跨调用保留
    // (src/control_line_read.rs), 所以中途超时不会丢半行。
    transport
        .set_read_timeout(Some(FORWARD_READ_POLL))
        .map_err(|err| err.to_string())?;
    run_with_transport(transport, options)
}

fn run_over_websocket(url: &str, options: ForwardClientOptions) -> Result<ForwardRunEnd, String> {
    // WebSocket 帧读取没有跨调用的半帧状态, 加读超时会在超时处错帧 —— 这里不设,
    // 收尾靠写侧 shutdown 打断阻塞读。
    let transport = ControlTransport::connect_websocket(url).map_err(|err| err.to_string())?;
    run_with_transport(transport, options)
}

fn run_with_transport(
    mut transport: ControlTransport,
    options: ForwardClientOptions,
) -> Result<ForwardRunEnd, String> {
    let writer = transport
        .try_clone_writer()
        .map_err(|err| err.to_string())?;
    let writer = Mutex::new(writer);
    let mut closer = transport
        .try_clone_writer()
        .map_err(|err| err.to_string())?;
    let io = ForwardClientIo {
        write: Arc::new(move |line: &str| {
            writer
                .lock()
                .map_err(|_| io::Error::other("control writer lock poisoned"))?
                .write_message(line)
        }),
        read: Box::new(move || transport.read_message()),
        close: Box::new(move || closer.shutdown()),
    };
    crate::control_forward::client::run_forward_client(io, options)
        .map_err(|err| render_client_error(&err))
}

fn run_over_zenoh(
    namespace: Option<String>,
    target_name: Option<String>,
    entry_point: Vec<String>,
    options: ForwardClientOptions,
) -> Result<ForwardRunEnd, String> {
    let namespace =
        crate::zenoh_identity::resolve_namespace(namespace.as_deref(), target_name.as_deref())
            .map_err(|err| err.to_string())?;
    if let Some(target_name) = target_name.as_deref() {
        crate::zenoh_identity::validate_daemon_name(target_name).map_err(|err| err.to_string())?;
    }
    crate::zenoh_control::run_client_forward(
        namespace.to_owned(),
        target_name,
        entry_point,
        3_000,
        options,
    )
    .map_err(|err| render_client_error(&err))
}

/// 客户端错误统一成一行可读回执: 结构化字段 (error_code) 原样保留。
fn render_client_error(err: &io::Error) -> String {
    let text = err.to_string();
    if text.trim_start().starts_with('{') {
        return pretty_error_object(&text).unwrap_or(text);
    }
    text
}

fn pretty_error_object(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let code = value
        .get("error_code")
        .and_then(|value| value.as_str())
        .unwrap_or("forward_failed");
    let message = value
        .get("error")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let hint = hint_for_code(code);
    Some(match hint {
        Some(hint) => format!("{code}: {message}\n  hint: {hint}"),
        None => format!("{code}: {message}"),
    })
}

fn hint_for_code(code: &str) -> Option<&'static str> {
    match code {
        "unsupported_by_target" => Some(
            "目标 daemon 不认识 @forward: 升级被控端的 rdog (需要 >= 本版本)",
        ),
        "local_port_in_use" => Some("换一个本端端口: `--listen 127.0.0.1:<other-port>` 或更改 `--map` 左侧端口"),
        "local_listen_failed" => Some(
            "检查 `--listen` 的地址是否属于本机、端口是否低于 1024 (需要特权)",
        ),
        "forward_remote_policy_denied" => Some(
            "目标不是 loopback, 而那台 daemon 的 [forward].dial_policy 是 loopback_only (默认): 在被控端配置里改成 \"any\" 或 \"allow_hosts\" (--allow-remote-host 只是提前声明意图, 不能单独放行)",
        ),
        "forward_non_loopback_dial_disabled" => Some(
            "daemon 的 [forward].dial_policy 是 loopback_only; 在被控端配置里改成 \"any\" 或 \"allow_hosts\" 后不必再加 --allow-remote-host",
        ),
        "forward_remote_host_not_allowed" => Some(
            "目标解析出的地址不在那台 daemon 的 [forward].allow_hosts 白名单内: 在配置里加上该网段/主机",
        ),
        "forward_stream_limit_reached" => Some(
            "单条转发会话的并发流已达上限 (128), 关掉闲置连接后重试",
        ),
        _ => None,
    }
}

/// `TARGET` 允许写成 `host:port`。
///
/// `resolve_control_invocation` 把单个带冒号的位置参数当 Zenoh daemon 名 (名字里本来
/// 不许有冒号, 所以那里不歧义), 但 `rdog forward 127.0.0.1:9222 ...` 是自然写法 ——
/// 这里先把它拆成 `host port`, 让 TCP 推断照常生效。
fn split_target_for_invocation(target: &str) -> Vec<String> {
    let Some((host, port)) = target.rsplit_once(':') else {
        return vec![target.to_owned()];
    };
    if host.is_empty() || port.parse::<u16>().is_err() || host.contains(':') {
        return vec![target.to_owned()];
    }
    vec![host.to_owned(), port.to_owned()]
}

/// `TARGET [SPEC]` / `TARGET [LOCAL] [REMOTE]` → (target, local, remote)。
fn split_positional(
    positional: &[String],
) -> Result<(String, ForwardEndpoint, ForwardEndpoint), String> {
    let Some((target, specs)) = positional.split_first() else {
        return Err(
            "用法: rdog forward <TARGET> <REMOTE> | <TARGET> <LOCAL> <REMOTE> | <TARGET> <LOCAL_PORT>:<REMOTE_PORT>"
                .to_owned(),
        );
    };

    match specs.len() {
        0 => Err(format!(
            "缺少转发端点: rdog forward {target} 9222 或 rdog forward {target} 3000:3000"
        )),
        1 => {
            let spec = specs[0].trim();
            if let Some((local_port, remote_port)) = split_port_pair(spec) {
                return Ok((
                    target.clone(),
                    ForwardEndpoint::parse(&format!("127.0.0.1:{local_port}"))
                        .map_err(|err| err.to_string())?,
                    ForwardEndpoint::parse(&format!("127.0.0.1:{remote_port}"))
                        .map_err(|err| err.to_string())?,
                ));
            }
            let remote = ForwardEndpoint::parse(spec).map_err(|err| err.to_string())?;
            let local = ForwardEndpoint::parse(&format!("127.0.0.1:{}", remote.port))
                .map_err(|err| err.to_string())?;
            Ok((target.clone(), local, remote))
        }
        2 => {
            let local = ForwardEndpoint::parse(specs[0].trim()).map_err(|err| err.to_string())?;
            let remote = ForwardEndpoint::parse(specs[1].trim()).map_err(|err| err.to_string())?;
            Ok((target.clone(), local, remote))
        }
        _ => Err("转发端点最多两个 (LOCAL REMOTE)".to_owned()),
    }
}

/// `3000:3000` 这种两端同号的简写。
fn split_port_pair(spec: &str) -> Option<(u32, u32)> {
    let (left, right) = spec.split_once(':')?;
    if left.is_empty() || right.is_empty() {
        return None;
    }
    if !left.chars().all(|ch| ch.is_ascii_digit()) || !right.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    Some((left.parse().ok()?, right.parse().ok()?))
}

/// `30m` / `2h` / `90s` / 裸数字 (秒)。
fn parse_ttl(input: Option<&str>) -> Result<Duration, String> {
    let Some(input) = input else {
        return Ok(DEFAULT_TTL);
    };
    let trimmed = input.trim();
    let (digits, unit) = if let Some(rest) = trimmed.strip_suffix("ms") {
        (rest, Duration::from_millis(1))
    } else if let Some(rest) = trimmed.strip_suffix('s') {
        (rest, Duration::from_secs(1))
    } else if let Some(rest) = trimmed.strip_suffix('m') {
        (rest, Duration::from_secs(60))
    } else if let Some(rest) = trimmed.strip_suffix('h') {
        (rest, Duration::from_secs(3600))
    } else {
        (trimmed, Duration::from_secs(1))
    };
    let value = digits
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("--ttl 需要形如 30m / 2h / 90s 的时长: {input}"))?;
    // u32 截断会让 `--ttl 4294967306` 变成 10s 通过检查; 溢出必须落到上限之外。
    let ttl = unit.saturating_mul(u32::try_from(value).unwrap_or(u32::MAX));
    if ttl < MIN_TTL || ttl > MAX_TTL {
        return Err(format!(
            "--ttl 必须在 {}s..={}s 之间",
            MIN_TTL.as_secs(),
            MAX_TTL.as_secs()
        ));
    }
    Ok(ttl)
}

fn list_forwards(json: bool) -> Result<(), String> {
    let snapshots = read_snapshots().map_err(|err| err.to_string())?;
    if json {
        let rendered: Vec<String> = snapshots
            .iter()
            .map(|snapshot| {
                let group = snapshot
                    .group_id
                    .as_ref()
                    .map(|id| format!(",\"group_id\":\"{id}\""))
                    .unwrap_or_default();
                format!(
                    "{{\"id\":\"{}\"{group},\"listen\":\"{}\",\"remote\":\"{}\",\"target\":\"{}\",\"status\":\"{}\",\"exposed\":{},\"dial_policy\":\"{}\",\"bytes_up\":{},\"bytes_down\":{},\"streams_open\":{},\"streams_total\":{},\"rejected\":{},\"created_at\":\"{}\",\"sampled_at_unix_ms\":{}}}",
                    snapshot.id,
                    crate::control_forward::client::json_escape(&snapshot.listen),
                    crate::control_forward::client::json_escape(&snapshot.remote),
                    crate::control_forward::client::json_escape(&snapshot.target),
                    snapshot.status,
                    snapshot.exposed,
                    crate::control_forward::client::json_escape(&snapshot.dial_policy),
                    snapshot.bytes_up,
                    snapshot.bytes_down,
                    snapshot.streams_open,
                    snapshot.streams_total,
                    snapshot.rejected,
                    snapshot.created_at,
                    snapshot.sampled_at_unix_ms
                )
            })
            .collect();
        println!("{{\"ok\":true,\"forwards\":[{}]}}", rendered.join(","));
        return Ok(());
    }

    if snapshots.is_empty() {
        println!("没有进行中的转发");
        return Ok(());
    }

    println!(
        "{:<38} {:<22} {:<22} {:<9} {:>10} {:>10} {:>6} {:>5} {:<20} GROUP",
        "ID", "LOCAL", "REMOTE", "STATUS", "UP", "DOWN", "CONNS", "REJ", "CREATED"
    );
    for snapshot in &snapshots {
        let local = if snapshot.exposed {
            format!("{} *exposed*", snapshot.listen)
        } else {
            snapshot.listen.clone()
        };
        // 非 loopback 目标要一眼能看出来: 这条转发把字节拨到了被控端所在网段的别处。
        let remote = if snapshot.dial_policy.starts_with("daemon_") {
            format!("{} *remote*", snapshot.remote)
        } else {
            snapshot.remote.clone()
        };
        println!(
            "{:<38} {:<22} {:<22} {:<9} {:>10} {:>10} {:>6} {:>5} {:<20} {}",
            snapshot.id,
            local,
            remote,
            snapshot.status,
            snapshot.bytes_up,
            snapshot.bytes_down,
            snapshot.streams_open,
            snapshot.rejected,
            snapshot.created_at,
            snapshot.group_id.as_deref().unwrap_or("-")
        );
    }
    println!(
        "\n*exposed* = 监听在非 loopback 地址; *remote* = 拨号目标不是被控端 loopback (依据 daemon 的 [forward].dial_policy); REJ = 因并发流上限被拒的本地连接;\n字节数为最近一次采样 (<=500ms 前)"
    );
    Ok(())
}

fn close_forward(forward_id: &str, json: bool) -> Result<(), String> {
    match request_close(forward_id).map_err(|err| err.to_string())? {
        Some(snapshot) => {
            if let Some(group_id) = snapshot.group_id {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"ok": true, "closed": forward_id, "group_id": group_id})
                    );
                } else {
                    println!("已请求结束转发组 {group_id}");
                }
            } else if json {
                println!(
                    "{{\"ok\":true,\"closed\":\"{}\",\"listen\":\"{}\",\"remote\":\"{}\"}}",
                    snapshot.id, snapshot.listen, snapshot.remote
                );
            } else {
                println!(
                    "已请求结束 {} -> {} ({})",
                    snapshot.listen, snapshot.remote, snapshot.id
                );
            }
            Ok(())
        }
        None => Err(format!(
            "没有找到转发 {forward_id} (用 `rdog forward --list` 看)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn forward_requires_listen_flag_for_non_loopback_local_addresses() {
        let error = |local, listen: Option<&str>| {
            run(ForwardArgs {
                transport: Some(crate::input::Transport::Iroh),
                url: None,
                namespace: None,
                target_name: None,
                entry_point: Vec::new(),
                listen: listen.map(str::to_owned),
                mappings: Vec::new(),
                ttl: None,
                allow_remote_host: false,
                json: false,
                list: false,
                close: None,
                positional: args(&["test.lab", local, "8081"]),
            })
            .unwrap_err()
        };
        let transport_error = "iroh control is dispatched before URL resolution";
        for addr in ["0.0.0.0:8080", "[::]:8080", "192.0.2.1:8080"] {
            let denied = error(addr, None);
            assert!(denied.contains("--listen"), "{addr}: {denied}");
            assert_eq!(error("8080", Some(addr)), transport_error);
        }
        for addr in ["8080", "127.0.0.1:8080", "[::1]:8080"] {
            assert_eq!(error(addr, None), transport_error);
        }
    }

    #[test]
    fn single_spec_defaults_the_local_host_to_loopback() {
        let (target, local, remote) = split_positional(&args(&["lab", "127.0.0.1:9222"])).unwrap();
        assert_eq!(target, "lab");
        assert_eq!(local.display(), "127.0.0.1:9222");
        assert_eq!(remote.display(), "127.0.0.1:9222");

        let (_, local, remote) = split_positional(&args(&["lab", "9222"])).unwrap();
        assert_eq!(local.display(), "127.0.0.1:9222");
        assert_eq!(remote.display(), "127.0.0.1:9222");
    }

    #[test]
    fn port_pair_shorthand_splits_both_sides() {
        let (_, local, remote) = split_positional(&args(&["lab", "3000:3001"])).unwrap();
        assert_eq!(local.display(), "127.0.0.1:3000");
        assert_eq!(remote.display(), "127.0.0.1:3001");
    }

    #[test]
    fn two_specs_use_the_first_as_local() {
        let (_, local, remote) =
            split_positional(&args(&["lab", "127.0.0.1:9223", "10.0.0.5:9222"])).unwrap();
        assert_eq!(local.display(), "127.0.0.1:9223");
        assert_eq!(remote.display(), "10.0.0.5:9222");
    }

    #[test]
    fn missing_spec_is_rejected_with_usage() {
        assert!(split_positional(&args(&["lab"])).is_err());
        assert!(split_positional(&[]).is_err());
        assert!(split_positional(&args(&["lab", "a", "b", "c"])).is_err());
    }

    #[test]
    fn ttl_accepts_documented_units() {
        assert_eq!(parse_ttl(None).unwrap(), DEFAULT_TTL);
        assert_eq!(parse_ttl(Some("90s")).unwrap(), Duration::from_secs(90));
        assert_eq!(parse_ttl(Some("30m")).unwrap(), Duration::from_secs(1800));
        assert_eq!(parse_ttl(Some("2h")).unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_ttl(Some("120")).unwrap(), Duration::from_secs(120));
        assert!(parse_ttl(Some("1s")).is_err());
        assert!(parse_ttl(Some("99h")).is_err());
        assert!(parse_ttl(Some("abc")).is_err());
    }
}
