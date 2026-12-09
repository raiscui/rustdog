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
    time::Duration,
};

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

/// daemon 侧的准入策略 (来自 `[forward]` 配置)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForwardPolicy {
    pub allow_non_loopback_dial: bool,
    pub max_sessions: usize,
    pub default_ttl: Duration,
    pub max_ttl: Duration,
}

impl ForwardPolicy {
    pub(crate) fn from_config(config: &crate::config::ForwardConfig) -> Self {
        Self {
            allow_non_loopback_dial: config.allow_non_loopback_dial,
            max_sessions: config.max_sessions,
            default_ttl: clamp_ttl(Duration::from_millis(config.default_ttl_ms)),
            max_ttl: clamp_ttl(Duration::from_millis(config.max_ttl_ms)),
        }
    }

    /// 判定这次请求能不能拨。
    ///
    /// 两条独立规则, 都 fail closed: 目标必须是 loopback, 或者客户端显式要求 + 本机配置
    /// 允许。返回 `(允许?, 回执里的 dial_policy 标签, 拒绝时的原因)`。
    /// `Err((原因码, 说明))`: 两种拒绝成因必须是两个码, 否则客户端的处置提示只会有一半对。
    pub(crate) fn admit_dial(
        &self,
        remote: &ForwardEndpoint,
        client_allows_non_loopback: bool,
    ) -> Result<&'static str, (&'static str, String)> {
        if remote.is_loopback() {
            return Ok("loopback_only");
        }
        if !client_allows_non_loopback {
            return Err((
                ERROR_REMOTE_POLICY_DENIED,
                format!(
                    "远端点 {} 不是 loopback; 需要客户端 `--allow-remote-host` 显式允许",
                    remote.display()
                ),
            ));
        }
        if !self.allow_non_loopback_dial {
            return Err((
                ERROR_NON_LOOPBACK_DISABLED,
                format!(
                    "daemon 策略拒绝拨非 loopback 端点 {}: `[forward].allow_non_loopback_dial` 未开启",
                    remote.display()
                ),
            ));
        }
        Ok("explicit_allow")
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

    #[test]
    fn dial_admission_requires_both_sides_to_agree() {
        let deny_all = ForwardPolicy {
            allow_non_loopback_dial: false,
            max_sessions: 8,
            default_ttl: DEFAULT_TTL,
            max_ttl: MAX_TTL,
        };
        let allow_all = ForwardPolicy {
            allow_non_loopback_dial: true,
            ..deny_all.clone()
        };
        let loopback = ForwardEndpoint::parse("127.0.0.1:9222").unwrap();
        let external = ForwardEndpoint::parse("10.1.2.3:9222").unwrap();

        assert_eq!(deny_all.admit_dial(&loopback, false), Ok("loopback_only"));
        assert_eq!(
            deny_all.admit_dial(&external, false).map_err(|err| err.0),
            Err(ERROR_REMOTE_POLICY_DENIED)
        );
        assert_eq!(
            deny_all.admit_dial(&external, true).map_err(|err| err.0),
            Err(ERROR_NON_LOOPBACK_DISABLED)
        );
        assert_eq!(
            allow_all.admit_dial(&external, false).map_err(|err| err.0),
            Err(ERROR_REMOTE_POLICY_DENIED)
        );
        assert_eq!(
            allow_all.admit_dial(&external, true),
            Ok("explicit_allow")
        );
    }

    #[test]
    fn ttl_is_bounded_on_both_ends() {
        let policy = ForwardPolicy {
            allow_non_loopback_dial: false,
            max_sessions: 8,
            default_ttl: DEFAULT_TTL,
            max_ttl: MAX_TTL,
        };
        assert_eq!(policy.resolve_ttl(None), Ok(DEFAULT_TTL));
        assert!(policy.resolve_ttl(Some(1_000)).is_err());
        assert!(policy.resolve_ttl(Some(MAX_TTL.as_millis() as u64 + 1)).is_err());
        assert_eq!(
            policy.resolve_ttl(Some(60_000)),
            Ok(Duration::from_secs(60))
        );
    }

    #[test]
    fn rfc3339_rendering_matches_known_instants() {
        assert_eq!(format_unix_millis(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_millis(1_765_281_708_000), "2025-12-09T12:01:48Z");
    }
}
