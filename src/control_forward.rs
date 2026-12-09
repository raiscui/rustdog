//! 端口转发 (specs/rdog-port-forward-plan.md)。
//!
//! 一条控制会话承载多条并发 TCP 流: 客户端在本机 listen, 被控端 daemon 为每条流拨
//! 远端 loopback 目标。帧族与 `@pty-*` 同形态 (文本帧 + base64), 不新造传输。
//!
//! 分工:
//! - 本模块: 端点解析/归一、loopback 准入判定、常量与稳定错误码 —— 客户端与 daemon
//!   必须用同一份判定, 否则「客户端说允许、daemon 说拒绝」会变成两边各写一套。
//! - `daemon`: daemon 侧拨号 hub 与会话循环。
//! - `client`: 本机监听、多路复用、状态快照 (`~/.rdog/forward/`)。

use std::{
    io,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    sync::Arc,
    time::Duration,
};

use crate::config::ForwardDialMode;

pub(crate) mod client;
pub(crate) mod daemon;

/// 单块字节上限 (原始字节)。base64 后约 43 KiB, 远低于
/// `control_line_read::MAX_CONTROL_MESSAGE_BYTES` (8 MiB)。
pub(crate) const FORWARD_CHUNK_BYTES: usize = 32 * 1024;

/// 每条 stream 的发送队列容量 (块数)。队列满即对读侧施加背压, 不丢字节、不涨内存。
pub(crate) const FORWARD_STREAM_QUEUE_CHUNKS: usize = 64;

/// 远端拨号超时。
pub(crate) const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// 客户端等待 `@forward-ready` 的上限。
pub(crate) const READY_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) const MIN_TTL: Duration = Duration::from_secs(10);
pub(crate) const MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);
pub(crate) const DEFAULT_TTL: Duration = Duration::from_secs(30 * 60);

/// 会话级错误码 (回执 `@response` 里的 `error_code`)。
pub(crate) const ERROR_REMOTE_POLICY_DENIED: &str = "forward_remote_policy_denied";
/// 客户端允许了, 但 daemon 侧策略没开 —— 与上面分开, 否则提示永远叫用户加开关。
pub(crate) const ERROR_NON_LOOPBACK_DISABLED: &str = "forward_non_loopback_dial_disabled";
pub(crate) const ERROR_REMOTE_HOST_INVALID: &str = "forward_remote_host_invalid";
/// 目标解析到了 `[forward].allow_hosts` 之外的地址 —— 与「策略根本没放开」分开,
/// 否则客户端看不出是「这台机器不许」还是「这个地址不许」。
pub(crate) const ERROR_REMOTE_HOST_NOT_ALLOWED: &str = "forward_remote_host_not_allowed";
pub(crate) const ERROR_SESSION_LIMIT: &str = "forward_session_limit_reached";
pub(crate) const ERROR_STREAMING_REQUIRED: &str = "forward_requires_streaming_session";
pub(crate) const ERROR_TTL_OUT_OF_RANGE: &str = "forward_ttl_out_of_range";
pub(crate) const ERROR_LOCAL_PORT_IN_USE: &str = "local_port_in_use";
pub(crate) const ERROR_LOCAL_LISTEN_FAILED: &str = "local_listen_failed";

/// stream 级拨号失败码 (`@forward-connect-failed.code`)。
pub(crate) const STREAM_REFUSED: &str = "remote_connect_refused";
pub(crate) const STREAM_TIMEOUT: &str = "remote_connect_timeout";
pub(crate) const STREAM_UNREACHABLE: &str = "remote_host_unreachable";
pub(crate) const STREAM_POLICY_DENIED: &str = "remote_policy_denied";
pub(crate) const STREAM_LIMIT: &str = "forward_stream_limit_reached";

/// 单条转发会话的并发流上限 (双方各自执行)。
///
/// 客户端每个本地连接在两边各占 2 条线程 + 2 个 fd; 不设上限时几百条连接就能
/// 撞上 macOS 默认的 `ulimit -n 256`。超限的流回 `forward_stream_limit_reached`。
pub(crate) const MAX_STREAMS_PER_SESSION: usize = 128;

/// daemon 侧准入策略与并发计数。
///
/// 策略在 daemon 启动时装一次 (`install_policy`), 因为 `@forward` 是在 transport 接收
/// 循环深处被认领的 —— 那条路径没有 config 句柄 (与 recording handler 同一处理)。
static POLICY: std::sync::OnceLock<ForwardPolicy> = std::sync::OnceLock::new();
static ACTIVE_SESSIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn install_policy(policy: ForwardPolicy) {
    let _ = POLICY.set(policy);
}

pub(crate) fn policy() -> ForwardPolicy {
    POLICY.get().cloned().unwrap_or_else(|| {
        ForwardPolicy::from_config(&crate::config::ForwardConfig::default())
    })
}

pub(crate) fn active_sessions() -> &'static std::sync::atomic::AtomicU64 {
    &ACTIVE_SESSIONS
}

/// 一条控制行是不是 `@forward` 请求。
///
/// 与 `parse_pty_open_request` 同形: 只有接收循环用来决定「这条会话交给 forward 认领」。
pub(crate) fn parse_forward_open_request(
    line: &str,
) -> io::Result<Option<(Option<u64>, crate::control_protocol::ForwardOpenRequest)>> {
    match crate::control_protocol::parse_control_line(line) {
        Ok(crate::control_protocol::ControlParseResult::Control(request)) => {
            let request_id = request.request_id;
            match request.command {
                crate::control_protocol::ControlCommand::ForwardOpen(open) => {
                    Ok(Some((request_id, open)))
                }
                _ => Ok(None),
            }
        }
        Ok(_) => Ok(None),
        Err(err) => Err(err),
    }
}

/// 建立失败必须回给客户端: 只 `return Err` 会让对端一直等 `@forward-ready`。
pub(crate) fn render_open_error(request_id: Option<u64>, err: &io::Error) -> String {
    let code = match err.kind() {
        io::ErrorKind::InvalidInput => 64,
        io::ErrorKind::PermissionDenied => 77,
        io::ErrorKind::Unsupported => 78,
        io::ErrorKind::WouldBlock => 69,
        _ => 70,
    };
    crate::control_core::render_protocol_error_response(request_id, code, &err.to_string())
}

/// 一个 `host:port` 端点。
///
/// 解析规则 (fail closed): 空 host 回落 `127.0.0.1`; 端口必须在 `1..=65535`。
/// loopback 判定只看**字面**: `localhost` / `127.0.0.0/8` / `::1` 是 loopback,
/// 其余一律不是 —— 不解析 DNS 后再判, 因为解析结果随环境变化, 判据不稳定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForwardEndpoint {
    pub host: String,
    pub port: u16,
}

impl ForwardEndpoint {
    pub(crate) fn parse(input: &str) -> io::Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "端点不能为空",
            ));
        }

        // 端口简写 `9222` = `127.0.0.1:9222`
        if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
            return Ok(Self {
                host: "127.0.0.1".to_owned(),
                port: parse_port(trimmed)?,
            });
        }

        let (host, port) = if let Some(rest) = trimmed.strip_prefix('[') {
            let Some((host, tail)) = rest.split_once(']') else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("IPv6 端点缺少 `]`: {input}"),
                ));
            };
            let port = tail.strip_prefix(':').ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("端点缺少端口: {input}"),
                )
            })?;
            (host.to_owned(), port)
        } else {
            match trimmed.rsplit_once(':') {
                Some((host, port)) => (host.to_owned(), port),
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("端点必须是 host:port 或纯端口: {input}"),
                    ))
                }
            }
        };

        let host = if host.is_empty() {
            "127.0.0.1".to_owned()
        } else {
            host
        };

        Ok(Self {
            host,
            port: parse_port(port)?,
        })
    }

    pub(crate) fn is_loopback(&self) -> bool {
        if self.host.eq_ignore_ascii_case("localhost") {
            return true;
        }
        match self.host.parse::<IpAddr>() {
            Ok(ip) => ip.is_loopback(),
            Err(_) => false,
        }
    }

    pub(crate) fn display(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// 所有解析结果 (拨号时逐个尝试: 「服务只听 v4 而 `::1` 排在前」不该连不上)。
    pub(crate) fn resolve_all(&self) -> io::Result<Vec<SocketAddr>> {
        let addrs: Vec<SocketAddr> = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("无法解析端点 {}: {err}", self.display()),
                )
            })?
            .collect();
        if addrs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("端点没有任何地址: {}", self.display()),
            ));
        }
        Ok(addrs)
    }

    pub(crate) fn resolve(&self) -> io::Result<SocketAddr> {
        let mut addrs = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("无法解析端点 {}: {err}", self.display()),
                )
            })?;
        addrs.next().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("端点没有任何地址: {}", self.display()),
            )
        })
    }
}

fn parse_port(input: &str) -> io::Result<u16> {
    let port = input.trim().parse::<u16>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("端口必须是 1..=65535 的整数: {input}"),
        )
    })?;
    if port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "端口不能为 0".to_owned(),
        ));
    }
    Ok(port)
}

/// 端点 → 地址列表。
///
/// 生产路径就是系统解析器 (`ForwardEndpoint::resolve_all`); 测试注入一个「第二次会返回
/// 别的地址」的解析器来钉「准入只解析一次, 拨的就是判定过的那几个地址」。
pub(crate) type ForwardResolver =
    Arc<dyn Fn(&ForwardEndpoint) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

/// daemon 侧的准入策略 (来自 `[forward]` 配置)。
#[derive(Clone)]
pub(crate) struct ForwardPolicy {
    pub(crate) dial_mode: ForwardDialMode,
    /// 原样的 `[forward].allow_hosts` (回执与 `@capabilities` 给人读)。
    pub(crate) allow_hosts: Vec<String>,
    pub(crate) max_sessions: usize,
    pub(crate) default_ttl: Duration,
    pub(crate) max_ttl: Duration,
    resolver: ForwardResolver,
}

impl std::fmt::Debug for ForwardPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForwardPolicy")
            .field("dial_mode", &self.dial_mode)
            .field("allow_hosts", &self.allow_hosts)
            .field("max_sessions", &self.max_sessions)
            .field("default_ttl", &self.default_ttl)
            .field("max_ttl", &self.max_ttl)
            .finish_non_exhaustive()
    }
}

impl ForwardPolicy {
    pub(crate) fn from_config(config: &crate::config::ForwardConfig) -> Self {
        // 配置校验已经在加载时把矛盾挡下; 走到 error 分支说明有人跳过了校验,
        // 这时宁可退到 loopback_only (fail closed) 也不猜一个更宽的策略。
        let dial_mode = config.dial_mode().unwrap_or_else(|err| {
            log::error!("[forward] 拨号策略无效, 按 loopback_only 运行: {err}");
            ForwardDialMode::LoopbackOnly
        });
        Self {
            dial_mode,
            allow_hosts: config.allow_hosts.clone(),
            max_sessions: config.max_sessions,
            default_ttl: clamp_ttl(Duration::from_millis(config.default_ttl_ms)),
            max_ttl: clamp_ttl(Duration::from_millis(config.max_ttl_ms)),
            resolver: Arc::new(|remote: &ForwardEndpoint| remote.resolve_all()),
        }
    }

    /// `@capabilities.port_forward.dial_policy` 的取值 (配置口径, 不是某次放行的依据)。
    pub(crate) fn dial_policy_name(&self) -> &'static str {
        match self.dial_mode {
            ForwardDialMode::LoopbackOnly => "loopback_only",
            ForwardDialMode::Any => "any",
            ForwardDialMode::AllowHosts(_) => "allow_hosts",
        }
    }

    /// 解析一次目标地址。**准入与拨号必须共用这一份结果** —— 再解析一次就是 TOCTOU:
    /// 判定之后把 DNS/hosts 改掉, 拨的就不是判定过的地址了。
    pub(crate) fn resolve(&self, remote: &ForwardEndpoint) -> io::Result<Vec<SocketAddr>> {
        (self.resolver)(remote)
    }

    #[cfg(test)]
    pub(crate) fn with_resolver(mut self, resolver: ForwardResolver) -> Self {
        self.resolver = resolver;
        self
    }

    /// 解析**之前**就能定的拒绝 —— 目前只有 `loopback_only` 下的非 loopback 目标。
    ///
    /// 顺序有语义: 先解析再判会把「必然被拒」的目标变成 daemon 上的一次 DNS 查询,
    /// 而且解析失败会把拒绝原因盖成 `forward_remote_host_invalid`、
    /// `forward non-loopback dial denied` 那行日志也不会写。放开前这类目标从不查。
    pub(crate) fn precheck_denial(
        &self,
        remote: &ForwardEndpoint,
        client_declared: bool,
    ) -> Option<(&'static str, String)> {
        if remote.is_loopback() || self.dial_mode != ForwardDialMode::LoopbackOnly {
            return None;
        }
        Some(if client_declared {
            (
                ERROR_NON_LOOPBACK_DISABLED,
                format!(
                    "daemon 策略拒绝拨非 loopback 端点 {}: `[forward].dial_policy` 是 loopback_only (默认), 旧开关 `allow_non_loopback_dial` 未开启",
                    remote.display()
                ),
            )
        } else {
            (
                ERROR_REMOTE_POLICY_DENIED,
                format!(
                    "远端点 {} 不是 loopback, 而 daemon 的 `[forward].dial_policy` 是 loopback_only; 要放开请在 daemon 配置里改成 any 或 allow_hosts",
                    remote.display()
                ),
            )
        })
    }

    /// 判定这次请求能不能拨。
    ///
    /// 判定只用 `resolved` (调用方在会话建立时解析的那一份), 不自己再解析。
    /// `Err((原因码, 说明))`: 拒绝成因按「哪条规则拒的」分开, 否则客户端的处置提示
    /// 只会有一半对。
    pub(crate) fn admit_dial(
        &self,
        remote: &ForwardEndpoint,
        resolved: &[SocketAddr],
        client_declared: bool,
    ) -> Result<&'static str, (&'static str, String)> {
        if remote.is_loopback() {
            // loopback 分支的既有语义 (#234): 解析出来仍必须是 loopback, 否则就是
            // 「连到解析器指的地方」而不是「连本机」。
            if let Some(bad) = resolved.iter().find(|addr| !addr.ip().is_loopback()) {
                return Err((
                    ERROR_REMOTE_POLICY_DENIED,
                    format!(
                        "端点 {} 解析到非 loopback 地址 {bad}; loopback 准入不许连到解析器指的地方",
                        remote.display()
                    ),
                ));
            }
            return Ok("loopback_only");
        }

        match &self.dial_mode {
            ForwardDialMode::LoopbackOnly => {
                if client_declared {
                    Err((
                        ERROR_NON_LOOPBACK_DISABLED,
                        format!(
                            "daemon 策略拒绝拨非 loopback 端点 {}: `[forward].dial_policy` 是 loopback_only (默认), 旧开关 `allow_non_loopback_dial` 未开启",
                            remote.display()
                        ),
                    ))
                } else {
                    Err((
                        ERROR_REMOTE_POLICY_DENIED,
                        format!(
                            "远端点 {} 不是 loopback, 而 daemon 的 `[forward].dial_policy` 是 loopback_only; 要放开请在 daemon 配置里改成 any 或 allow_hosts",
                            remote.display()
                        ),
                    ))
                }
            }
            ForwardDialMode::Any => Ok("daemon_any"),
            ForwardDialMode::AllowHosts(patterns) => {
                // 对解析后的**每个**地址判: 任一不在白名单就整条拒 (混合地址不许
                // 靠「先试中的那个」蒙过去), 全在才逐地址尝试。
                for addr in resolved {
                    if !patterns.iter().any(|pattern| pattern.matches(addr.ip())) {
                        return Err((
                            ERROR_REMOTE_HOST_NOT_ALLOWED,
                            format!(
                                "端点 {} 解析到 {addr}, 不在 `[forward].allow_hosts` 内 (白名单: {})",
                                remote.display(),
                                self.allow_hosts.join(", ")
                            ),
                        ));
                    }
                }
                Ok("daemon_allow_hosts")
            }
        }
    }

    pub(crate) fn resolve_ttl(&self, requested_ms: Option<u64>) -> Result<Duration, String> {
        let ttl = match requested_ms {
            Some(ms) => Duration::from_millis(ms),
            None => self.default_ttl,
        };
        if ttl < MIN_TTL || ttl > self.max_ttl {
            return Err(format!(
                "ttl 必须在 {}s..={}s 之间",
                MIN_TTL.as_secs(),
                self.max_ttl.as_secs()
            ));
        }
        Ok(ttl)
    }
}

fn clamp_ttl(ttl: Duration) -> Duration {
    ttl.clamp(MIN_TTL, MAX_TTL)
}

/// 拨号错误 → 稳定原因码。
pub(crate) fn dial_error_code(err: &io::Error) -> &'static str {
    match err.kind() {
        io::ErrorKind::ConnectionRefused => STREAM_REFUSED,
        io::ErrorKind::TimedOut => STREAM_TIMEOUT,
        io::ErrorKind::PermissionDenied => STREAM_POLICY_DENIED,
        _ => STREAM_UNREACHABLE,
    }
}

/// 进程是否还活着。用于判 `~/.rdog/forward/<id>.json` 的属主是否还在。
///
/// unix 上用 `kill(pid, 0)` (只探活, 不发信号); Windows 上没有等价的无依赖探测,
/// 只靠快照的 `sampled_at` 新鲜度判 (属主每 500ms 重写, 5s 不更新即视为消失)。
pub(crate) fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 {
            return false;
        }
        // SAFETY: kill(pid, 0) 只做存在性/权限检查, 不发送信号。
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

pub(crate) fn now_rfc3339() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis())
        .unwrap_or_default();
    format_unix_millis(millis)
}

/// `YYYY-MM-DDThh:mm:ssZ` (秒级精度, 与既有 frame 的 `ended_at` 同形)。
pub(crate) fn format_unix_millis(millis: u128) -> String {
    let secs = millis / 1000;
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant 的 `civil_from_days` (1970-01-01 起的天数 → 年月日)。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_parsing_follows_the_documented_shorthands() {
        assert_eq!(
            ForwardEndpoint::parse("9222").unwrap(),
            ForwardEndpoint {
                host: "127.0.0.1".to_owned(),
                port: 9222
            }
        );
        assert_eq!(
            ForwardEndpoint::parse("127.0.0.1:9222").unwrap(),
            ForwardEndpoint {
                host: "127.0.0.1".to_owned(),
                port: 9222
            }
        );
        assert_eq!(
            ForwardEndpoint::parse(":3000").unwrap(),
            ForwardEndpoint {
                host: "127.0.0.1".to_owned(),
                port: 3000
            }
        );
        assert_eq!(
            ForwardEndpoint::parse("[::1]:8080").unwrap().display(),
            "[::1]:8080"
        );
        assert!(ForwardEndpoint::parse("0").is_err());
        assert!(ForwardEndpoint::parse("99999").is_err());
        assert!(ForwardEndpoint::parse("host-without-port").is_err());
    }

    #[test]
    fn loopback_classification_is_literal() {
        for input in ["127.0.0.1:1", "127.9.9.9:1", "localhost:1", "[::1]:1"] {
            assert!(
                ForwardEndpoint::parse(input).unwrap().is_loopback(),
                "{input} 应当判为 loopback"
            );
        }
        for input in ["10.0.0.1:1", "example.com:1", "192.168.1.5:1", "[::2]:1"] {
            assert!(
                !ForwardEndpoint::parse(input).unwrap().is_loopback(),
                "{input} 不应判为 loopback"
            );
        }
    }

    fn policy_with(
        dial_policy: Option<crate::config::ForwardDialPolicy>,
        allow_hosts: &[&str],
    ) -> ForwardPolicy {
        ForwardPolicy::from_config(&crate::config::ForwardConfig {
            allow_non_loopback_dial: None,
            dial_policy,
            allow_hosts: allow_hosts
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect(),
            ..Default::default()
        })
    }

    fn addr(text: &str) -> SocketAddr {
        text.parse().expect("addr")
    }

    #[test]
    fn loopback_only_denies_remote_targets_with_a_reason_per_cause() {
        let policy = policy_with(None, &[]);
        let loopback = ForwardEndpoint::parse("127.0.0.1:9222").unwrap();
        let external = ForwardEndpoint::parse("10.1.2.3:9222").unwrap();

        assert_eq!(
            policy.admit_dial(&loopback, &[addr("127.0.0.1:9222")], false),
            Ok("loopback_only")
        );
        assert_eq!(
            policy
                .admit_dial(&external, &[addr("10.1.2.3:9222")], false)
                .map_err(|err| err.0),
            Err(ERROR_REMOTE_POLICY_DENIED)
        );
        assert_eq!(
            policy
                .admit_dial(&external, &[addr("10.1.2.3:9222")], true)
                .map_err(|err| err.0),
            Err(ERROR_NON_LOOPBACK_DISABLED)
        );
    }

    /// `loopback_only` 的拒绝必须在解析之前: 否则一个必然被拒的目标会变成 daemon 上的
    /// 一次 DNS 查询, 解析失败还会把拒绝原因盖成 `forward_remote_host_invalid`。
    #[test]
    fn loopback_only_denies_before_any_lookup() {
        let loopback_only = policy_with(None, &[]);
        let external = ForwardEndpoint::parse("no-such-host.invalid:80").unwrap();
        assert_eq!(
            loopback_only
                .precheck_denial(&external, false)
                .map(|(code, _)| code),
            Some(ERROR_REMOTE_POLICY_DENIED)
        );
        assert_eq!(
            loopback_only
                .precheck_denial(&external, true)
                .map(|(code, _)| code),
            Some(ERROR_NON_LOOPBACK_DISABLED)
        );
        // loopback 目标要解析后才判 (解析结果必须仍是 loopback), 不能在预检里放行或拒绝。
        assert!(loopback_only
            .precheck_denial(&ForwardEndpoint::parse("127.0.0.1:1").unwrap(), false)
            .is_none());
        // 放开模式要靠解析结果判, 预检一律不拒绝。
        for policy in [
            policy_with(Some(crate::config::ForwardDialPolicy::Any), &[]),
            policy_with(
                Some(crate::config::ForwardDialPolicy::AllowHosts),
                &["10.0.0.0/8"],
            ),
        ] {
            assert!(policy.precheck_denial(&external, false).is_none());
        }
    }

    /// 回归 #234: loopback 端点解析到非 loopback 地址时不许拨 (hosts/DNS 指到别处)。
    #[test]
    fn loopback_target_resolving_off_loopback_is_denied() {
        let policy = policy_with(Some(crate::config::ForwardDialPolicy::Any), &[]);
        let localhost = ForwardEndpoint::parse("localhost:9222").unwrap();
        let err = policy
            .admit_dial(&localhost, &[addr("10.1.2.3:9222")], false)
            .map_err(|err| err.0);
        assert_eq!(err, Err(ERROR_REMOTE_POLICY_DENIED));
    }

    #[test]
    fn any_policy_admits_remote_targets_without_a_client_flag() {
        let policy = policy_with(Some(crate::config::ForwardDialPolicy::Any), &[]);
        let external = ForwardEndpoint::parse("10.1.2.3:9222").unwrap();
        assert_eq!(
            policy.admit_dial(&external, &[addr("10.1.2.3:9222")], false),
            Ok("daemon_any")
        );
        assert_eq!(policy.dial_policy_name(), "any");
    }

    #[test]
    fn allow_hosts_judges_every_resolved_address() {
        let policy = policy_with(
            Some(crate::config::ForwardDialPolicy::AllowHosts),
            &["10.0.0.0/8", "192.168.5.7"],
        );
        let external = ForwardEndpoint::parse("svc.internal:9222").unwrap();

        assert_eq!(
            policy.admit_dial(&external, &[addr("10.9.9.9:9222")], false),
            Ok("daemon_allow_hosts")
        );
        assert_eq!(
            policy.admit_dial(&external, &[addr("192.168.5.7:9222")], false),
            Ok("daemon_allow_hosts")
        );
        // 解析出多个地址时, 任一不在白名单就整条拒 —— 不许「先连中的那个」蒙过去。
        let mixed = policy
            .admit_dial(
                &external,
                &[addr("10.9.9.9:9222"), addr("172.16.0.1:9222")],
                false,
            )
            .map_err(|err| err.0);
        assert_eq!(mixed, Err(ERROR_REMOTE_HOST_NOT_ALLOWED));

        let (code, message) = policy
            .admit_dial(&external, &[addr("172.16.0.1:9222")], false)
            .expect_err("outside the whitelist");
        assert_eq!(code, ERROR_REMOTE_HOST_NOT_ALLOWED);
        assert!(
            message.contains("allow_hosts") && message.contains("172.16.0.1"),
            "拒绝理由要点明白名单与被拒地址: {message}"
        );
    }

    #[test]
    fn allow_hosts_matches_ipv4_mapped_addresses() {
        let policy = policy_with(
            Some(crate::config::ForwardDialPolicy::AllowHosts),
            &["10.0.0.0/8"],
        );
        let external = ForwardEndpoint::parse("svc.internal:9222").unwrap();
        assert_eq!(
            policy.admit_dial(&external, &[addr("[::ffff:10.1.2.3]:9222")], false),
            Ok("daemon_allow_hosts")
        );
    }

    #[test]
    fn ttl_is_bounded_on_both_ends() {
        let policy = policy_with(None, &[]);
        assert_eq!(policy.resolve_ttl(None), Ok(DEFAULT_TTL));
        assert!(policy.resolve_ttl(Some(1_000)).is_err());
        assert!(policy
            .resolve_ttl(Some(MAX_TTL.as_millis() as u64 + 1))
            .is_err());
        assert_eq!(
            policy.resolve_ttl(Some(60_000)),
            Ok(Duration::from_secs(60))
        );
    }

    #[test]
    fn rfc3339_rendering_matches_known_instants() {
        assert_eq!(format_unix_millis(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_unix_millis(1_765_281_708_000),
            "2025-12-09T12:01:48Z"
        );
    }
}
