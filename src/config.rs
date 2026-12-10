use figment::{
    providers::{Env, Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, ErrorKind},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use zenoh::config::EndPoint;

use crate::control_transport::ControlTransportKind;

const DEFAULT_CONFIG_FILE_NAME: &str = "rdog.toml";

/// unixpipe FIFO base 路径总长上限(单位:字节)。
///
/// macOS 的 `sun_path` 限制是 104 字节。
/// Zenoh 1.8.0 会从 base 路径派生 `<base>_downlink`,后缀 9 字节。
/// 因此 base 必须卡在 95 字节以内,避免运行时 FIFO 创建失败。
pub(crate) const UNIXPIPE_SOCKET_PATH_MAX_BYTES: usize = 95;

const LEGACY_CONFIG_FILE_NAME: &str = "rcat.toml";
const WINDOWS_CONFIG_FILE_NAME: &str = "rdog_win.toml";
const MACOS_CONFIG_FILE_NAME: &str = "rdog_macos.toml";
const LINUX_CONFIG_FILE_NAME: &str = "rdog_linux.toml";
const LEGACY_WINDOWS_CONFIG_FILE_NAME: &str = "rcat_win.toml";
const LEGACY_MACOS_CONFIG_FILE_NAME: &str = "rcat_macos.toml";
const LEGACY_LINUX_CONFIG_FILE_NAME: &str = "rcat_linux.toml";

const WINDOWS_EXAMPLE_CONFIG_TEMPLATE: &str = include_str!("../rdog_win.toml");
const MACOS_EXAMPLE_CONFIG_TEMPLATE: &str = include_str!("../rdog_macos.toml");
const LINUX_EXAMPLE_CONFIG_TEMPLATE: &str = include_str!("../rdog_linux.toml");

/// `rdog daemon` 的完整运行配置。
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct DaemonConfig {
    pub daemon: DaemonSettings,
    pub key: KeyConfig,
    pub auth: AuthConfig,
    pub tls: TlsConfig,
    pub cdp: CdpConfig,
    pub forward: ForwardConfig,
    pub observation: ObservationConfig,
    pub file_transfer: FileTransferConfig,
    pub coding: crate::coding::model::CodingConfig,
    pub hidden: HiddenResidentConfig,
    pub outbound: OutboundConfig,
    pub inbound: InboundConfig,
    pub zenoh: ZenohConfig,
}

/// TLS 机密性配置 (issue #88, spec: specs/rdog-tls-plan.md)。
///
/// `enabled = true` 时 listen endpoints 的 tcp/ 切换为 tls/ 并注入
/// ~/.rdog/tls/ 的证书材料 (rdog auth tls-init 生成)。默认 false:
/// 加密是增量能力, 不做默认安全翻转 (与 [auth] 的语义差异已在 spec 记录)。
/// CDP 远程通道配置 (specs/cdp-remote-lane-spec.md 决策 3)。
///
/// `enabled = false` (默认) 时 `@cdp*` 全部拒绝 — CDP 等同被控端任意
/// 代码执行, 默认不开放。开启后也仅连本机回环 debug 端口。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct CdpConfig {
    pub enabled: bool,
}

impl Default for CdpConfig {
    fn default() -> Self {
        Self { enabled: false }
    }
}

/// `[forward].dial_policy` 的取值。
///
/// 这是**那台被控机的配置**在说「谁能被我拨」, 不是客户端逐次声明的开关:
/// agent 想临时连某台远端内网机器上的服务时, 不需要记得加 `--allow-remote-host`。
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ForwardDialPolicy {
    /// 只拨本机 loopback (默认)。
    LoopbackOnly,
    /// 任意目标地址、任意端口 —— 由这台机器的配置明确写下。
    Any,
    /// 只拨 `[forward].allow_hosts` 里的网段/主机 (对解析后的每个地址判, 不看端口)。
    AllowHosts,
}

impl ForwardDialPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LoopbackOnly => "loopback_only",
            Self::Any => "any",
            Self::AllowHosts => "allow_hosts",
        }
    }
}

/// 生效的拨号策略 —— 配置校验通过、`allow_hosts` 已解析成可判定的网段之后。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardDialMode {
    LoopbackOnly,
    Any,
    AllowHosts(Vec<ForwardHostPattern>),
}

/// `allow_hosts` 的一项: 单个 IP (`192.168.5.7`) 或 CIDR (`10.0.0.0/8`)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardHostPattern {
    network: IpAddr,
    prefix: u8,
}

impl ForwardHostPattern {
    fn parse(input: &str) -> io::Result<Self> {
        let trimmed = input.trim();
        let (addr_text, prefix_text) = match trimmed.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (trimmed, None),
        };
        let network = addr_text.parse::<IpAddr>().map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("[forward].allow_hosts 的 {input:?} 不是 IP 或 CIDR: {err}"),
            )
        })?;
        let max_prefix = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix_text {
            Some(text) => text.parse::<u8>().map_err(|err| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("[forward].allow_hosts 的 {input:?} 前缀长度非法: {err}"),
                )
            })?,
            None => max_prefix,
        };
        if prefix > max_prefix {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("[forward].allow_hosts 的 {input:?} 前缀长度超过 {max_prefix}"),
            ));
        }
        Ok(Self { network, prefix })
    }

    /// 判一个**已解析**的地址。IPv4-mapped IPv6 先归一 (解析器偶尔给 `::ffff:a.b.c.d`)。
    pub fn matches(&self, addr: IpAddr) -> bool {
        let addr = addr.to_canonical();
        match (self.network, addr) {
            (IpAddr::V4(network), IpAddr::V4(addr)) => prefix_match(
                u32::from(network) as u128,
                u32::from(addr) as u128,
                32,
                self.prefix,
            ),
            (IpAddr::V6(network), IpAddr::V6(addr)) => {
                prefix_match(u128::from(network), u128::from(addr), 128, self.prefix)
            }
            _ => false,
        }
    }

    pub fn display(&self) -> String {
        format!("{}/{}", self.network, self.prefix)
    }
}

fn prefix_match(network: u128, addr: u128, bits: u8, prefix: u8) -> bool {
    if prefix == 0 {
        return true;
    }
    let shift = bits as u32 - prefix as u32;
    (network >> shift) == (addr >> shift)
}

/// 端口转发配置 (specs/rdog-port-forward-plan.md)。
///
/// 默认只拨本机 loopback: 放开等于允许把被控端当跳板去连它所在网段的别处, 所以
/// 「放开到哪里」必须是那台机器的配置里白纸黑字写下来的。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ForwardConfig {
    /// 旧开关 (2026-12 之前唯一的口子): `true` 等价 `dial_policy = "any"`。
    ///
    /// 保留是为了老配置不失效; 与 `dial_policy` 同时显式写且语义矛盾时按配置错误报,
    /// 不静默取其一。`None` = 没写过。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_non_loopback_dial: Option<bool>,
    /// 拨号策略: `loopback_only` (默认) / `any` / `allow_hosts`。`None` = 未写。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dial_policy: Option<ForwardDialPolicy>,
    /// `dial_policy = "allow_hosts"` 时生效的目标白名单 (IP 或 CIDR, 不按端口)。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_hosts: Vec<String>,
    /// 同一 daemon 上并发的 forward 会话上限。
    pub max_sessions: usize,
    /// 客户端未指定 TTL 时使用的会话寿命。
    pub default_ttl_ms: u64,
    /// 会话寿命硬上限; 请求超过它按 `forward_ttl_out_of_range` 拒。
    pub max_ttl_ms: u64,
}

impl Default for ForwardConfig {
    fn default() -> Self {
        Self {
            allow_non_loopback_dial: None,
            dial_policy: None,
            allow_hosts: Vec::new(),
            max_sessions: 8,
            default_ttl_ms: 30 * 60 * 1000,
            max_ttl_ms: 24 * 60 * 60 * 1000,
        }
    }
}

impl ForwardConfig {
    /// 把配置收敛成一条可用策略; 矛盾或写错的配置**拒绝启动**, 不猜。
    pub fn dial_mode(&self) -> io::Result<ForwardDialMode> {
        let policy = match (self.allow_non_loopback_dial, self.dial_policy) {
            // 两个键都显式写了: 只接受语义一致 (true+any / false+loopback_only)。
            (Some(legacy), Some(policy)) => {
                let legacy_policy = if legacy {
                    ForwardDialPolicy::Any
                } else {
                    ForwardDialPolicy::LoopbackOnly
                };
                if legacy_policy != policy {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "[forward].allow_non_loopback_dial = {legacy} 与 [forward].dial_policy = \"{}\" 互相矛盾; 二者只留一个, 或写成语义一致的组合",
                            policy.as_str()
                        ),
                    ));
                }
                policy
            }
            (Some(true), None) => ForwardDialPolicy::Any,
            (Some(false), None) | (None, None) => ForwardDialPolicy::LoopbackOnly,
            (None, Some(policy)) => policy,
        };

        match policy {
            ForwardDialPolicy::AllowHosts => {
                if self.allow_hosts.is_empty() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "[forward].dial_policy = \"allow_hosts\" 但 [forward].allow_hosts 为空; 那样等于全部拒绝, 请显式写上网段或用 \"loopback_only\"",
                    ));
                }
                let patterns = self
                    .allow_hosts
                    .iter()
                    .map(|entry| ForwardHostPattern::parse(entry))
                    .collect::<io::Result<Vec<_>>>()?;
                Ok(ForwardDialMode::AllowHosts(patterns))
            }
            ForwardDialPolicy::Any | ForwardDialPolicy::LoopbackOnly => {
                if !self.allow_hosts.is_empty() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "[forward].allow_hosts 只在 dial_policy = \"allow_hosts\" 时生效; 当前 dial_policy = \"{}\" 会静默忽略这些网段",
                            policy.as_str()
                        ),
                    ));
                }
                Ok(if policy == ForwardDialPolicy::Any {
                    ForwardDialMode::Any
                } else {
                    ForwardDialMode::LoopbackOnly
                })
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TlsConfig {
    pub enabled: bool,
    /// mTLS 双向证书认证 (client 也需证书)。
    pub enable_mtls: bool,
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            enable_mtls: false,
        }
    }
}

/// 认证配置 (issue #81, spec: specs/rdog-authentication-plan.md)。
///
/// `enabled = false` 是显式过渡开关: 启动时打 WARNING, 只服务于迁移期,
/// 不是长期形态 (安全默认是开启)。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct AuthConfig {
    pub enabled: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// `@key` 命令的送达后端配置。
///
/// 2026-08-03 (wayfinder #36): 让 @key 在 macOS 上默认通过 AX press 执行,
/// 单字符按键在焦点窗口 AX 树中找匹配按钮并按它; 找不到则 fallback 到
/// 模拟按键。其他平台(无 AX)默认 simulated。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct KeyConfig {
    pub delivery_backend: KeyDeliveryBackend,
}

impl Default for KeyConfig {
    fn default() -> Self {
        Self {
            delivery_backend: KeyDeliveryBackend::default_for_platform(),
        }
    }
}

/// `@key` 的送达后端。
///
/// - `ax_press`: 单字符按键先尝试在当前聚焦窗口 AX 树中匹配按钮并按它,
///   找不到匹配按钮时 fallback 到模拟按键。
/// - `simulated`: 始终用 enigo 模拟按键(历史行为)。
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeyDeliveryBackend {
    AxPress,
    Simulated,
}

impl KeyDeliveryBackend {
    /// 平台默认: macOS 有 AX 能力, 默认 ax_press; 其他平台默认 simulated。
    pub fn default_for_platform() -> Self {
        if cfg!(target_os = "macos") {
            Self::AxPress
        } else {
            Self::Simulated
        }
    }
}

/// daemon 级别的通用设置。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct DaemonSettings {
    pub retry_seconds: u64,
}

/// Windows 隐藏常驻模式的附加配置。
///
/// 这部分配置不会改变普通 `daemon` 的默认行为。
/// 只有显式进入隐藏常驻入口时才会被使用。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct HiddenResidentConfig {
    pub log_file: PathBuf,
}

/// GUI observation 持久化状态配置。
///
/// 这里的 durable state 只保存 observation metadata 和 selector 线索。
/// 短期 `@eN` ref 仍然只能在当前 daemon 进程内使用。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ObservationConfig {
    pub durable_enabled: bool,
    pub state_dir: Option<PathBuf>,
    pub retention_observations: usize,
    pub retention_bytes: u64,
    pub cleanup_interval_seconds: u64,
    pub retention_days: u64,
    pub persist_values: bool,
    pub persist_screenshots: bool,
    pub write_ref_cache: bool,
}

/// 双向分块文件传输 lane 的回收参数与 bulk 门禁
/// (specs/file-transfer-control-spec.md, specs/rdog-bulk-direct-only-spec.md §2.4)。
///
/// 回收三项是"没有进展的会话什么时候被回收", 门禁三项是"什么能进来":
/// 大小上限、并发上限、可续传窗口。后者不是可选的优化 —— 没有它, 一次被拒的
/// 178 MB 上传照样会先落满盘再失败。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct FileTransferConfig {
    /// 空闲过期阈值: 超过该时长没有 `@file-chunk` / `@file-read` 进展的会话被回收,
    /// 半成品一并删除。被拒绝或中断的传输必须靠它兜底 —— 那种场景不会有人来调 `@file-cancel`。
    pub idle_timeout_ms: u64,
    /// 后台回收线程的扫描间隔。
    pub sweep_interval_ms: u64,
    /// 单文件大小上限。在 `@put-file` 按声明 size 拒一次, 在 `@file-chunk` 按累计写入**再**拒一次
    /// (声明可以撒谎)。
    pub max_bytes: u64,
    /// daemon 侧并发会话上限, 超出返回稳定码 `bulk_session_limit_reached`。
    pub max_concurrent_sessions: usize,
    /// 可续传半成品的保留窗口, 必须**大于** `idle_timeout_ms`: 空闲回收先把会话移出注册表,
    /// 半成品按本窗口留到能续传为止。两个值倒过来就是"移出即删", 续传窗口形同不存在。
    pub resume_window_ms: u64,
    /// 客户端侧单块应答超时, 超时即 `@file-cancel` 并失败。daemon 不读它, 但只有在这里
    /// 才能让"客户端怎么等"和"服务端留多久"共用一份配置。
    pub chunk_ack_timeout_ms: u64,
}

/// 主动连出端点的配置。
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct OutboundConfig {
    pub enabled: bool,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub shell: Option<String>,
    pub mode: EndpointMode,
}

/// 被动监听端点的配置。
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct InboundConfig {
    pub enabled: bool,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub shell: Option<String>,
    pub mode: EndpointMode,
    pub transport: ControlTransportKind,
}

/// Zenoh router/client control-plane profile 的配置。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ZenohConfig {
    pub enabled: bool,
    pub mode: ZenohMode,
    pub namespace: String,
    pub daemon_name: Option<String>,
    /// Legacy peer-era field kept only to produce explicit migration errors.
    pub connect_endpoints: Vec<String>,
    pub listen_endpoints: Vec<String>,
    pub scout_interfaces: Option<String>,
    pub request_timeout_ms: u64,
    pub startup_guard_window_ms: u64,
    pub key_input_events: KeyInputEventsConfig,
    pub discovery: LanDiscoveryConfig,
    /// 本机 fast path 的 unixpipe 配置。
    /// macOS / Linux 默认 `enabled = true`,Windows 编译期强制 `false`。
    /// 客户端可以借此走本机 FIFO link,避免 UDP loopback 的协议开销。
    pub unixpipe: UnixpipeConfig,
}

pub(crate) const DEFAULT_LAN_DISCOVERY_PORT: u16 = 7450;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct LanDiscoveryConfig {
    pub enabled: bool,
    pub probe_listen: std::net::SocketAddrV4,
}

impl Default for LanDiscoveryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            probe_listen: std::net::SocketAddrV4::new(
                std::net::Ipv4Addr::UNSPECIFIED,
                DEFAULT_LAN_DISCOVERY_PORT,
            ),
        }
    }
}

/// `@key` 成功执行后,对外发布 Zenoh 键盘事件的配置。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct KeyInputEventsConfig {
    pub enabled: bool,
    #[serde(alias = "key_expr")]
    pub keyexpr: String,
}

/// 本机 fast path 的 unixpipe 配置。
///
/// `enabled = true` 时,daemon 会按 (namespace, daemon_name) 推导一条 FIFO base 路径,
/// 加入 zenoh listen_endpoints。客户端优先尝试 unixpipe connect,失败再回退 UDP scout。
///
/// 注意:Windows 上 `enabled` 在编译期被强制为 `false`,运行时不可改。
/// 不用 `#[derive(Default)]` 是因为 unix / windows 平台 `enabled` 默认值不同,
/// 需要两个 `impl Default` 走 `#[cfg(unix)]` / `#[cfg(windows)]` 分支。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct UnixpipeConfig {
    /// 是否启用 unixpipe endpoint。
    /// macOS / Linux 默认 `true`,Windows 默认 `false`(编译期强制)。
    pub enabled: bool,
    /// 是否把当前 daemon 声明为本 namespace 的本机默认 daemon。
    /// 默认关闭,避免测试 daemon 或临时 daemon 自动抢占 `rdog control @<line>`。
    pub local_default: bool,
    /// 预留的本机别名字段。第一阶段只解析和校验,不把别名当成真实 daemon_name。
    pub local_alias: Option<String>,
    /// 显式覆盖 unixpipe base 路径。
    ///
    /// 字段名沿用历史 `socket_path`,但 Zenoh 1.8.0 实际创建的是 FIFO:
    /// `<base>_uplink` / `<base>_downlink`。
    /// None = 按 (namespace, daemon_name) 自动推导
    /// `{run_dir}/{namespace}__{daemon_name}.pipe`(`run_dir` 为 `$XDG_RUNTIME_DIR/rdog`
    /// 或 `~/.rdog/run`,超长名字压缩成 `<slug>-<8位哈希>.pipe`),规则见 `src/local_run.rs`。
    /// 显式给的路径在配置校验时必须满足 base 长度上限(<= 95 字节)。
    pub socket_path: Option<PathBuf>,
}

/// daemon 端点的会话模式。
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum EndpointMode {
    #[default]
    Interactive,
    Control,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ZenohMode {
    #[default]
    Router,
    #[serde(alias = "peer")]
    PeerLegacy,
}

impl Default for DaemonSettings {
    fn default() -> Self {
        Self { retry_seconds: 5 }
    }
}

impl Default for HiddenResidentConfig {
    fn default() -> Self {
        Self {
            log_file: PathBuf::from("rdog_hidden.log"),
        }
    }
}

impl Default for FileTransferConfig {
    fn default() -> Self {
        Self {
            idle_timeout_ms: 15 * 60 * 1000,
            sweep_interval_ms: 60 * 1000,
            // 1 GiB: 容得下 2026-10-06 规格里记录的 178 MB 模型件, 同时不让"把整个库传过去"
            // 这类误用在没有任何门禁的情况下发生。
            max_bytes: 1024 * 1024 * 1024,
            max_concurrent_sessions: 8,
            // 24h: 远大于 idle_timeout 的 15min —— 空闲回收只说明"没人来了", 不说明"数据无效",
            // 半成品要留到客户端第二天回来还能接上。
            resume_window_ms: 24 * 60 * 60 * 1000,
            chunk_ack_timeout_ms: 30 * 1000,
        }
    }
}

impl Default for ObservationConfig {
    fn default() -> Self {
        Self {
            durable_enabled: true,
            state_dir: None,
            retention_observations: 256,
            retention_bytes: 50 * 1024 * 1024,
            cleanup_interval_seconds: 60 * 60,
            retention_days: 7,
            persist_values: false,
            persist_screenshots: false,
            write_ref_cache: true,
        }
    }
}

impl Default for ZenohConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: ZenohMode::Router,
            namespace: String::new(),
            daemon_name: None,
            connect_endpoints: Vec::new(),
            listen_endpoints: Vec::new(),
            scout_interfaces: None,
            request_timeout_ms: 3_000,
            startup_guard_window_ms: 1_000,
            key_input_events: KeyInputEventsConfig::default(),
            discovery: LanDiscoveryConfig::default(),
            unixpipe: UnixpipeConfig::default(),
        }
    }
}

impl Default for KeyInputEventsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            keyexpr: String::new(),
        }
    }
}

#[cfg(unix)]
impl Default for UnixpipeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            local_default: false,
            local_alias: None,
            socket_path: None,
        }
    }
}

#[cfg(windows)]
impl Default for UnixpipeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            local_default: false,
            local_alias: None,
            socket_path: None,
        }
    }
}

impl DaemonConfig {
    /// 返回当前配置计算出的重试间隔。
    pub fn retry_interval(&self) -> Duration {
        Duration::from_secs(self.daemon.retry_seconds)
    }
}

/// 从默认值、TOML 配置和环境变量中加载 daemon 配置。
#[cfg_attr(not(any(test, windows)), allow(dead_code))]
pub fn load_daemon_config(config_path: Option<&Path>) -> io::Result<DaemonConfig> {
    let config = load_daemon_config_unvalidated(config_path)?;
    validate_daemon_config(&config)?;
    Ok(config)
}

/// 从默认值、TOML 配置和环境变量中加载 daemon 配置,但暂不做最终校验。
///
/// 这个入口只给“CLI 还要继续覆盖 transport/profile 字段”的路径使用。
pub fn load_daemon_config_unvalidated(config_path: Option<&Path>) -> io::Result<DaemonConfig> {
    let figment = build_figment(config_path)?;
    let config: DaemonConfig = figment.extract().map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("无法解析 daemon 配置: {err}"),
        )
    })?;

    Ok(config)
}

pub(crate) fn load_client_scout_interfaces() -> io::Result<Option<String>> {
    build_figment(None)?
        .extract_inner("zenoh.scout_interfaces")
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))
}

pub(crate) fn validate_scout_interfaces(value: Option<&str>) -> io::Result<Option<&str>> {
    let value = value.map(str::trim).filter(|value| !value.is_empty());
    if value.is_some_and(|value| value.split(',').any(|item| item.trim().is_empty())) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh.scout_interfaces 不能包含空的 IP 或接口名",
        ));
    }
    Ok(value)
}

/// 在当前目录生成三份平台配置模版。
///
/// 默认不会覆盖已有文件。
/// 只有显式传入 `force = true` 时,才允许重写现有平台模板。
pub fn write_example_configs_in_place(force: bool) -> io::Result<Vec<PathBuf>> {
    write_example_configs(force)
}

/// 用户级默认配置目录 (`~/.rdog/`)。
///
/// 解析优先级:
/// - `$HOME/.rdog` (unix) / `%USERPROFILE%\.rdog` (Windows)
///
/// `$HOME` / `%USERPROFILE%` 未设置时返回 `None`,调用方跳过用户目录档,
/// 保持与现有 cwd 行为一致 (不因用户目录缺失而失败)。
pub fn resolve_user_config_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .map(|home| home.join(".rdog"))
    } else {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join(".rdog"))
    }
}

fn build_figment(config_path: Option<&Path>) -> io::Result<Figment> {
    let mut figment = Figment::from(Serialized::defaults(DaemonConfig::default()));

    // 只有两种情况会尝试读文件:
    // 1. 用户显式传了 `--config`,此时文件缺失要报错。
    // 2. 默认平台文件存在,此时自动合并进去。
    if let Some(config_path) = config_path {
        let resolved_path = config_path.to_path_buf();

        if !resolved_path.exists() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                format!("找不到配置文件: {}", resolved_path.display()),
            ));
        }

        figment = figment.merge(Toml::file(&resolved_path));
    } else {
        // 分层查找 (后 merge 覆盖前 merge):
        // 1. 用户级默认目录 `~/.rdog/<platform>.toml` (本机默认 daemon 的配置真相源)
        // 2. cwd 平台文件 + legacy 候选 (项目级覆盖)
        if let Some(user_dir) = resolve_user_config_dir() {
            let user_candidate = user_dir.join(default_platform_config_file_name());
            if user_candidate.exists() {
                figment = figment.merge(Toml::file(&user_candidate));
            }
        }
        for candidate_path in default_config_file_candidates() {
            if candidate_path.exists() {
                // 新 `rdog_*` 文件是默认真相源。
                // 旧 `rcat_*` 和 `rcat.toml` 只作为升级 fallback,避免已有部署立刻失效。
                figment = figment.merge(Toml::file(&candidate_path));
                break;
            }
        }
    }

    Ok(figment
        // 旧前缀只作为升级兼容层。
        // 新旧同时存在时,后 merge 的 `RDOG_` 保持最高优先级。
        .merge(Env::prefixed("RCAT_").split("__"))
        .merge(Env::prefixed("RDOG_").split("__")))
}

fn default_platform_config_file_name() -> &'static str {
    if cfg!(windows) {
        WINDOWS_CONFIG_FILE_NAME
    } else if cfg!(target_os = "macos") {
        MACOS_CONFIG_FILE_NAME
    } else {
        LINUX_CONFIG_FILE_NAME
    }
}

fn legacy_platform_config_file_name() -> &'static str {
    if cfg!(windows) {
        LEGACY_WINDOWS_CONFIG_FILE_NAME
    } else if cfg!(target_os = "macos") {
        LEGACY_MACOS_CONFIG_FILE_NAME
    } else {
        LEGACY_LINUX_CONFIG_FILE_NAME
    }
}

fn default_config_file_candidates() -> [PathBuf; 4] {
    [
        PathBuf::from(default_platform_config_file_name()),
        PathBuf::from(legacy_platform_config_file_name()),
        PathBuf::from(DEFAULT_CONFIG_FILE_NAME),
        PathBuf::from(LEGACY_CONFIG_FILE_NAME),
    ]
}

fn example_config_templates() -> [(&'static str, &'static str); 3] {
    [
        (WINDOWS_CONFIG_FILE_NAME, WINDOWS_EXAMPLE_CONFIG_TEMPLATE),
        (MACOS_CONFIG_FILE_NAME, MACOS_EXAMPLE_CONFIG_TEMPLATE),
        (LINUX_CONFIG_FILE_NAME, LINUX_EXAMPLE_CONFIG_TEMPLATE),
    ]
}

fn write_example_configs(force: bool) -> io::Result<Vec<PathBuf>> {
    let templates = example_config_templates();

    // 默认写入用户级配置目录 `~/.rdog/`;该目录不存在时创建。
    let target_dir = resolve_user_config_dir().ok_or_else(|| {
        io::Error::new(
            ErrorKind::NotFound,
            "无法解析用户配置目录: 未设置 $HOME (unix) / %USERPROFILE% (Windows)",
        )
    })?;
    fs::create_dir_all(&target_dir)?;

    if !force {
        for (file_name, _) in templates {
            let path = target_dir.join(file_name);
            if path.exists() {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!(
                        "配置文件已存在: {}。如需覆盖,请使用 `rdog config init --force`",
                        path.display()
                    ),
                ));
            }
        }
    }

    let mut written_paths = Vec::with_capacity(templates.len());
    for (file_name, contents) in templates {
        let path = target_dir.join(file_name);
        fs::write(&path, contents)?;
        written_paths.push(path);
    }

    Ok(written_paths)
}

#[cfg_attr(not(any(test, windows)), allow(dead_code))]
fn validate_daemon_config(config: &DaemonConfig) -> io::Result<()> {
    validate_key_config(&config.key)?;
    validate_coding_config(config)?;

    if !config.outbound.enabled && !config.inbound.enabled && !config.zenoh.enabled {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "daemon 至少要启用一个端点,请在配置中打开 outbound、inbound 或 zenoh",
        ));
    }

    validate_endpoint(
        "outbound",
        config.outbound.enabled,
        config.outbound.host.as_deref(),
        config.outbound.port,
        config.outbound.shell.as_deref(),
    )?;
    validate_endpoint(
        "inbound",
        config.inbound.enabled,
        config.inbound.host.as_deref(),
        config.inbound.port,
        config.inbound.shell.as_deref(),
    )?;
    if config.inbound.transport == ControlTransportKind::WebSocket
        && config.inbound.mode != EndpointMode::Control
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "phase 1 websocket transport 只允许和 inbound.mode = \"control\" 组合",
        ));
    }
    validate_zenoh_config(
        &config.zenoh,
        config.outbound.enabled || config.inbound.enabled,
    )?;
    validate_observation_config(&config.observation)?;
    validate_file_transfer_config(&config.file_transfer)?;
    // 拨号策略是安全边界: 矛盾/写错的配置在这里挡下, 而不是留到第一条转发。
    validate_forward_config(&config.forward)?;

    Ok(())
}

fn validate_forward_config(config: &ForwardConfig) -> io::Result<()> {
    config.dial_mode().map(|_| ())
}

/// 校验 `@key` 配置。
///
/// `delivery_backend` 是 serde enum, 非法值在反序列化时已报错;
/// 这里保留显式校验入口, 便于未来增加跨字段约束。
fn validate_key_config(config: &KeyConfig) -> io::Result<()> {
    match config.delivery_backend {
        KeyDeliveryBackend::AxPress | KeyDeliveryBackend::Simulated => Ok(()),
    }
}

/// 供 Zenoh router daemon CLI 路径复用的配置校验入口。
pub fn validate_zenoh_daemon_profile(config: &DaemonConfig) -> io::Result<()> {
    validate_coding_config(config)?;
    validate_zenoh_config(
        &config.zenoh,
        config.outbound.enabled || config.inbound.enabled,
    )?;
    validate_observation_config(&config.observation)?;
    validate_file_transfer_config(&config.file_transfer)?;
    validate_forward_config(&config.forward)
}

/// TCP daemon 路径的严格校验。
///
/// 当最终 transport 解析为 TCP 时,不能因为 `[zenoh] enabled=true`
/// 就绕过“至少一个 TCP endpoint 启用”的基本约束。
pub fn validate_tcp_daemon_profile(config: &DaemonConfig) -> io::Result<()> {
    validate_coding_config(config)?;
    if !config.outbound.enabled && !config.inbound.enabled {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "TCP daemon 至少要启用一个端点,请在配置中打开 outbound 或 inbound,或改用 zenoh transport",
        ));
    }

    validate_endpoint(
        "outbound",
        config.outbound.enabled,
        config.outbound.host.as_deref(),
        config.outbound.port,
        config.outbound.shell.as_deref(),
    )?;
    validate_endpoint(
        "inbound",
        config.inbound.enabled,
        config.inbound.host.as_deref(),
        config.inbound.port,
        config.inbound.shell.as_deref(),
    )?;
    validate_observation_config(&config.observation)?;
    validate_file_transfer_config(&config.file_transfer)?;
    // 拨号策略是安全边界: 矛盾/写错的配置在这里挡下, 而不是留到第一条转发。
    validate_forward_config(&config.forward)?;

    Ok(())
}

fn validate_coding_config(config: &DaemonConfig) -> io::Result<()> {
    config
        .coding
        .validate()
        .map_err(|err| io::Error::new(ErrorKind::InvalidInput, err))?;
    if config.coding.enabled && !config.auth.enabled {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "coding requires authentication",
        ));
    }
    Ok(())
}

fn validate_observation_config(config: &ObservationConfig) -> io::Result<()> {
    if config.retention_observations == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "observation.retention_observations 必须大于 0",
        ));
    }

    if config.retention_bytes < 1024 * 1024 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "observation.retention_bytes 不能小于 1 MiB",
        ));
    }

    if config.cleanup_interval_seconds == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "observation.cleanup_interval_seconds 必须大于 0",
        ));
    }

    if config.retention_days == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "observation.retention_days 必须大于 0",
        ));
    }

    if config
        .state_dir
        .as_ref()
        .is_some_and(|path| path.as_os_str().is_empty())
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "observation.state_dir 不能是空字符串; 省略该字段表示使用平台默认路径",
        ));
    }

    Ok(())
}

/// 校验文件传输的回收参数。
///
/// 两项都必须大于 0: 0 会让过期判定退化成"每个请求都回收"或"worker 空转",
/// 两种情况都不是"关闭回收"的写法 —— 想要长阈值就写大数, 不拿 0 当"禁用"。
fn validate_file_transfer_config(config: &FileTransferConfig) -> io::Result<()> {
    if config.idle_timeout_ms == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "file_transfer.idle_timeout_ms 必须大于 0",
        ));
    }

    if config.sweep_interval_ms == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "file_transfer.sweep_interval_ms 必须大于 0",
        ));
    }

    if config.max_bytes == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "file_transfer.max_bytes 必须大于 0 (0 会让所有传输都被拒, 不是\"不限制\")",
        ));
    }

    if config.max_concurrent_sessions == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "file_transfer.max_concurrent_sessions 必须大于 0",
        ));
    }

    // 跨字段: 窗口必须严格大于空闲阈值. 相等或更小时, 会话被 sweep 移出的那一刻半成品就到期,
    // 续传窗口等于不存在 —— 而配置表面上看是给了窗口的, 这种"看起来有"最难排查。
    if config.resume_window_ms <= config.idle_timeout_ms {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "file_transfer.resume_window_ms ({}) 必须大于 idle_timeout_ms ({}): 否则半成品在会话被回收时立即过期, 续传窗口不存在",
                config.resume_window_ms, config.idle_timeout_ms
            ),
        ));
    }

    if config.chunk_ack_timeout_ms == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "file_transfer.chunk_ack_timeout_ms 必须大于 0",
        ));
    }

    Ok(())
}

fn validate_zenoh_config(config: &ZenohConfig, tcp_endpoints_enabled: bool) -> io::Result<()> {
    if !config.enabled {
        return Ok(());
    }

    if config.mode == ZenohMode::PeerLegacy {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "旧配置 `zenoh.mode = \"peer\"` 已废弃; 请改用 `zenoh.mode = \"router\"`",
        ));
    }

    if tcp_endpoints_enabled {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "首版不支持同时启用 zenoh 与 inbound/outbound TCP endpoint",
        ));
    }

    let Some(daemon_name) = config.daemon_name.as_deref() else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh 已启用,但缺少 daemon_name",
        ));
    };
    crate::zenoh_identity::validate_daemon_name(daemon_name)?;
    let _ = crate::zenoh_identity::resolve_namespace(Some(&config.namespace), Some(daemon_name))?;

    if config.request_timeout_ms == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh.request_timeout_ms 必须大于 0",
        ));
    }

    if config.startup_guard_window_ms == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh.startup_guard_window_ms 必须大于 0",
        ));
    }

    validate_key_input_events_config(&config.key_input_events)?;
    validate_scout_interfaces(config.scout_interfaces.as_deref())?;

    if config
        .connect_endpoints
        .iter()
        .any(|endpoint| endpoint.trim().is_empty())
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh.connect_endpoints 不能包含空字符串",
        ));
    }

    if !config.connect_endpoints.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "router profile 不再使用 `zenoh.connect_endpoints`; 请把 daemon 入口写到 `zenoh.listen_endpoints`, control 侧改用 `--entry-point`",
        ));
    }

    if config
        .listen_endpoints
        .iter()
        .any(|endpoint| endpoint.trim().is_empty())
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh.listen_endpoints 不能包含空字符串",
        ));
    }

    if config.listen_endpoints.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh.listen_endpoints 至少需要一个 endpoint,并且必须包含一个非 serial 的 control 入口",
        ));
    }

    let mut has_client_reachable_endpoint = false;
    let mut all_tcp_udp_loopback = None;
    for endpoint in &config.listen_endpoints {
        let parsed = parse_zenoh_endpoint(endpoint)?;
        if !is_serial_endpoint(endpoint) {
            has_client_reachable_endpoint = true;
        }
        if matches!(parsed.protocol().as_str(), "tcp" | "udp") {
            *all_tcp_udp_loopback.get_or_insert(true) &=
                is_loopback_listener(parsed.address().as_str());
        }
    }

    if !has_client_reachable_endpoint {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "router profile 至少需要一个非 serial 的 listen endpoint,供 `rdog control` 自动发现并加入网络（`--entry-point` 仅作 fallback）",
        ));
    }

    validate_unixpipe_config(&config.unixpipe)?;

    if all_tcp_udp_loopback == Some(true) {
        log::warn!(
            "Zenoh 的 TCP/UDP 入口仅监听回环地址，外部主机无法经这些入口接入；跨机请改用具体网卡地址或 0.0.0.0。"
        );
    }

    Ok(())
}

fn validate_unixpipe_config(config: &UnixpipeConfig) -> io::Result<()> {
    if config.local_default && !config.enabled {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh.unixpipe.local_default = true 需要同时启用 zenoh.unixpipe.enabled = true",
        ));
    }

    if let Some(alias) = config.local_alias.as_deref() {
        validate_unixpipe_alias(alias)?;
    }

    let Some(path) = config.socket_path.as_ref() else {
        return Ok(());
    };

    let path_str = path.as_os_str();
    if path_str.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh.unixpipe.socket_path 不能为空字符串",
        ));
    }

    if path_str.len() > UNIXPIPE_SOCKET_PATH_MAX_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "zenoh.unixpipe.socket_path 太长: {} 字节,上限 {} 字节(macOS sun_path 限制 104 字节,Zenoh unixpipe 会派生 _uplink/_downlink FIFO,留 9 字节容差)",
                path_str.len(),
                UNIXPIPE_SOCKET_PATH_MAX_BYTES
            ),
        ));
    }

    Ok(())
}

fn validate_unixpipe_alias(alias: &str) -> io::Result<()> {
    if alias.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh.unixpipe.local_alias 不能为空字符串; 省略该字段表示不启用别名",
        ));
    }

    if alias.contains('/') || alias.contains(char::is_whitespace) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("zenoh.unixpipe.local_alias 不能包含 `/` 或空白字符(实际: {alias:?})"),
        ));
    }

    Ok(())
}

fn validate_key_input_events_config(config: &KeyInputEventsConfig) -> io::Result<()> {
    if !config.enabled {
        return Ok(());
    }

    let keyexpr = config.keyexpr.trim();
    if keyexpr.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zenoh.key_input_events 已启用,但缺少 keyexpr",
        ));
    }

    zenoh::key_expr::nonwild_keyexpr::new(keyexpr).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("zenoh.key_input_events.keyexpr 非法: {err}"),
        )
    })?;

    Ok(())
}

fn parse_zenoh_endpoint(endpoint: &str) -> io::Result<EndPoint> {
    endpoint.parse::<EndPoint>().map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("无法解析 zenoh endpoint `{endpoint}`: {err}"),
        )
    })
}

fn is_loopback_listener(address: &str) -> bool {
    address.parse::<SocketAddr>().map_or_else(
        |_| {
            address.rsplit_once(':').is_some_and(|(host, _)| {
                host.strip_suffix('.')
                    .unwrap_or(host)
                    .eq_ignore_ascii_case("localhost")
            })
        },
        |addr| addr.ip().to_canonical().is_loopback(),
    )
}

fn is_serial_endpoint(endpoint: &str) -> bool {
    endpoint.trim_start().starts_with("serial/")
}

fn validate_endpoint(
    name: &str,
    enabled: bool,
    host: Option<&str>,
    port: Option<u16>,
    shell: Option<&str>,
) -> io::Result<()> {
    if !enabled {
        return Ok(());
    }

    if host.is_none_or(str::is_empty) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{name} 已启用,但缺少 host"),
        ));
    }

    if port.is_none() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{name} 已启用,但缺少 port"),
        ));
    }

    if shell.is_none_or(str::is_empty) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{name} 已启用,但缺少 shell"),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use figment::Jail;

    #[test]
    fn scout_interfaces_require_nonempty_list_items() {
        assert_eq!(validate_scout_interfaces(Some("  ")).unwrap(), None);
        assert_eq!(
            validate_scout_interfaces(Some(" Ethernet 2, 192.168.1.10 ")).unwrap(),
            Some("Ethernet 2, 192.168.1.10")
        );
        for value in [",192.168.1.10", "Ethernet 2,", "en0, ,en1"] {
            assert_eq!(
                validate_scout_interfaces(Some(value)).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn coding_requires_authentication() {
        let mut config = DaemonConfig::default();
        assert!(!config.coding.enabled);
        config.coding.enabled = true;
        config.auth.enabled = false;
        assert!(validate_coding_config(&config).is_err());
    }

    fn to_figment_error(err: io::Error) -> figment::Error {
        figment::Error::from(err.to_string())
    }

    /// 把"用户 home"指向 jail 目录, 使 `<home>/.rdog` 解析到 jail 内。
    ///
    /// 按平台设**该平台真正被读的那个变量** (`resolve_user_config_dir` 走
    /// `cfg!(windows)` 分支: unix 读 `$HOME`, Windows 读 `%USERPROFILE%`)。
    /// 只设 HOME 在 Windows 上必然落到 "未设置用户配置目录" 分支 ——
    /// `jail.clear_env()` 会把两个变量连同进程其余环境一起抹掉, 测试进程里
    /// 本来有值的 USERPROFILE 也在内, 那是纯测试侧的 unix 假设。
    fn point_home_at_jail(jail: &mut Jail) -> PathBuf {
        let home = jail.directory().to_path_buf();
        let home_value = home.to_string_lossy();
        #[cfg(windows)]
        jail.set_env("USERPROFILE", home_value.as_ref());
        #[cfg(not(windows))]
        jail.set_env("HOME", home_value.as_ref());
        home
    }

    mod load_daemon_config {
        use super::*;

        #[test]
        fn client_scout_interfaces_should_read_only_the_scout_override() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                assert_eq!(
                    load_client_scout_interfaces().map_err(to_figment_error)?,
                    None
                );

                jail.create_file(
                    default_platform_config_file_name(),
                    "[zenoh]\nscout_interfaces = \"Ethernet 2,192.168.1.10\"\nrequest_timeout_ms = \"invalid\"\n",
                )?;
                assert_eq!(
                    load_client_scout_interfaces()
                        .map_err(to_figment_error)?
                        .as_deref(),
                    Some("Ethernet 2,192.168.1.10")
                );
                jail.set_env("RDOG_ZENOH__SCOUT_INTERFACES", "auto");
                assert_eq!(
                    load_client_scout_interfaces()
                        .map_err(to_figment_error)?
                        .as_deref(),
                    Some("auto")
                );
                Ok(())
            });
        }

        #[test]
        fn should_use_defaults_when_no_file_or_env_present() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                let config = load_daemon_config(None).unwrap_err();

                assert_eq!(config.kind(), ErrorKind::InvalidInput);
                Ok(())
            });
        }

        #[test]
        fn should_override_toml_values_with_environment_variables() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[outbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;
                jail.set_env("RDOG_OUTBOUND__PORT", "5555");

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.outbound.port, Some(5555));
                assert_eq!(config.daemon.retry_seconds, 5);
                assert_eq!(config.outbound.mode, EndpointMode::Interactive);
                assert_eq!(config.inbound.transport, ControlTransportKind::Tcp);
                Ok(())
            });
        }

        #[test]
        fn should_accept_legacy_environment_variables_as_fallback() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("RCAT_OUTBOUND__ENABLED", "true");
                jail.set_env("RCAT_OUTBOUND__HOST", "127.0.0.1");
                jail.set_env("RCAT_OUTBOUND__PORT", "4444");
                jail.set_env("RCAT_OUTBOUND__SHELL", "/bin/bash");

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert!(config.outbound.enabled);
                assert_eq!(config.outbound.port, Some(4444));
                Ok(())
            });
        }

        #[test]
        fn should_prefer_new_environment_variables_over_legacy_fallback() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("RCAT_OUTBOUND__ENABLED", "true");
                jail.set_env("RCAT_OUTBOUND__HOST", "127.0.0.1");
                jail.set_env("RCAT_OUTBOUND__PORT", "4444");
                jail.set_env("RCAT_OUTBOUND__SHELL", "/bin/bash");
                jail.set_env("RDOG_OUTBOUND__PORT", "5555");

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.outbound.port, Some(5555));
                Ok(())
            });
        }

        #[test]
        fn should_fail_when_explicit_config_file_is_missing() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                let err = load_daemon_config(Some(Path::new("missing.toml"))).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::NotFound);
                Ok(())
            });
        }

        /// 写一份合法(启用 inbound)的配置文本,port 可调以便区分来源。
        fn valid_inbound_config(port: u16) -> String {
            format!(
                r#"[inbound]
enabled = true
host = "127.0.0.1"
port = {port}
shell = "/bin/bash"
"#
            )
        }

        fn write_user_config(jail: &mut figment::Jail, contents: &str) -> PathBuf {
            let home = point_home_at_jail(jail);
            let user_dir = home.join(".rdog");
            std::fs::create_dir_all(&user_dir).expect("user dir should be created");
            let path = user_dir.join(default_platform_config_file_name());
            std::fs::write(&path, contents).expect("user config should be written");
            path
        }

        #[test]
        fn should_load_user_config_dir_when_cwd_has_no_platform_file() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                write_user_config(jail, &valid_inbound_config(7777));

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.inbound.port, Some(7777));
                Ok(())
            });
        }

        #[test]
        fn should_prefer_cwd_platform_file_over_user_config_dir() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                write_user_config(jail, &valid_inbound_config(7777));
                jail.create_file(
                    default_platform_config_file_name(),
                    &valid_inbound_config(8888),
                )?;

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.inbound.port, Some(8888));
                Ok(())
            });
        }

        #[test]
        fn should_let_environment_override_user_config_dir() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                write_user_config(jail, &valid_inbound_config(7777));
                jail.set_env("RDOG_INBOUND__PORT", "9999");

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.inbound.port, Some(9999));
                Ok(())
            });
        }

        #[test]
        fn should_skip_user_config_dir_when_home_is_unset() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    &valid_inbound_config(8888),
                )?;

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.inbound.port, Some(8888));
                Ok(())
            });
        }

        #[test]
        fn should_ignore_user_config_dir_when_explicit_config_is_given() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                write_user_config(jail, &valid_inbound_config(7777));
                let explicit = jail.directory().join("explicit.toml");
                std::fs::write(&explicit, valid_inbound_config(6666)).map_err(to_figment_error)?;

                let config = load_daemon_config(Some(&explicit)).map_err(to_figment_error)?;

                assert_eq!(config.inbound.port, Some(6666));
                Ok(())
            });
        }

        #[test]
        fn should_fail_when_enabled_outbound_is_missing_host() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[outbound]
enabled = true
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                Ok(())
            });
        }

        #[test]
        fn should_default_key_backend_to_platform_default() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[outbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let config = load_daemon_config(None).map_err(to_figment_error)?;
                let expected = crate::config::KeyDeliveryBackend::default_for_platform();

                assert_eq!(config.key.delivery_backend, expected);
                Ok(())
            });
        }

        #[test]
        fn should_override_key_backend_from_toml() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[outbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"

[key]
delivery_backend = "simulated"
"#,
                )?;

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(
                    config.key.delivery_backend,
                    crate::config::KeyDeliveryBackend::Simulated
                );
                Ok(())
            });
        }

        #[test]
        fn should_reject_unknown_key_backend() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[outbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"

[key]
delivery_backend = "invalid-backend"
"#,
                )?;

                let err = load_daemon_config(None).unwrap_err();

                assert!(
                    matches!(err.kind(), ErrorKind::InvalidData | ErrorKind::InvalidInput),
                    "unexpected error kind: {:?}",
                    err.kind()
                );
                assert!(
                    err.to_string().contains("delivery_backend")
                        || err.to_string().contains("unknown variant")
                        || err.to_string().contains("无法解析"),
                    "unexpected error: {err}"
                );
                Ok(())
            });
        }

        #[test]
        fn should_reject_websocket_transport_when_inbound_mode_is_interactive() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[inbound]
enabled = true
host = "127.0.0.1"
port = 5555
shell = "/bin/bash"
mode = "interactive"
transport = "websocket"
"#,
                )?;

                let err = load_daemon_config(None).unwrap_err();

                assert!(matches!(
                    err.kind(),
                    ErrorKind::InvalidInput | ErrorKind::InvalidData
                ));
                assert!(
                    err.to_string()
                        .contains("只允许和 inbound.mode = \"control\" 组合"),
                    "unexpected error: {err}"
                );
                Ok(())
            });
        }

        #[test]
        fn should_load_hidden_log_file_from_toml() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[hidden]
log_file = "custom-hidden.log"

[inbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.hidden.log_file, PathBuf::from("custom-hidden.log"));
                Ok(())
            });
        }

        #[test]
        fn should_load_observation_config_from_toml_and_env() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[observation]
durable_enabled = true
state_dir = "custom-observations"
retention_observations = 16
retention_bytes = 2097152
cleanup_interval_seconds = 17
retention_days = 8
persist_values = false
persist_screenshots = false
write_ref_cache = true

[inbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;
                jail.set_env("RDOG_OBSERVATION__RETENTION_OBSERVATIONS", "32");

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert!(config.observation.durable_enabled);
                assert_eq!(
                    config.observation.state_dir,
                    Some(PathBuf::from("custom-observations"))
                );
                assert_eq!(config.observation.retention_observations, 32);
                assert_eq!(config.observation.retention_bytes, 2_097_152);
                assert_eq!(config.observation.cleanup_interval_seconds, 17);
                assert_eq!(config.observation.retention_days, 8);
                assert!(!config.observation.persist_values);
                assert!(!config.observation.persist_screenshots);
                assert!(config.observation.write_ref_cache);
                Ok(())
            });
        }

        #[test]
        fn should_reject_invalid_observation_retention() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[observation]
retention_observations = 0
retention_bytes = 2097152

[inbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("retention_observations"));
                Ok(())
            });
        }

        #[test]
        fn should_reject_too_small_observation_retention_bytes() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[observation]
retention_bytes = 1024

[inbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("retention_bytes"));
                Ok(())
            });
        }

        #[test]
        fn should_reject_zero_observation_cleanup_limits() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[observation]
cleanup_interval_seconds = 0
retention_days = 0

[inbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("cleanup_interval_seconds"));
                Ok(())
            });
        }

        #[test]
        fn should_reject_zero_file_transfer_recovery_limits() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[file_transfer]
idle_timeout_ms = 0

[inbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("idle_timeout_ms"));

                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[file_transfer]
sweep_interval_ms = 0

[inbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;
                let err = load_daemon_config(None).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("sweep_interval_ms"));

                // 跨字段: 续传窗口不大于空闲阈值时, 会话被回收的那一刻半成品就到期,
                // 窗口形同不存在 —— 而配置表面上看是给了窗口的。
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[file_transfer]
idle_timeout_ms = 60000
resume_window_ms = 60000

[inbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;
                let err = load_daemon_config(None).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("resume_window_ms"));

                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[file_transfer]
max_bytes = 0

[inbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;
                let err = load_daemon_config(None).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("max_bytes"));
                Ok(())
            });
        }

        #[test]
        fn should_fallback_to_default_rdog_toml_when_platform_file_is_missing() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    DEFAULT_CONFIG_FILE_NAME,
                    r#"[outbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.outbound.port, Some(4444));
                Ok(())
            });
        }

        #[test]
        fn should_fallback_to_legacy_platform_config_when_new_platform_file_is_missing() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    legacy_platform_config_file_name(),
                    r#"[outbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.outbound.port, Some(4444));
                Ok(())
            });
        }

        #[test]
        fn should_prefer_new_platform_config_over_legacy_platform_config() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    default_platform_config_file_name(),
                    r#"[outbound]
enabled = true
host = "127.0.0.1"
port = 5555
shell = "/bin/bash"
"#,
                )?;
                jail.create_file(
                    legacy_platform_config_file_name(),
                    r#"[outbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.outbound.port, Some(5555));
                Ok(())
            });
        }

        #[test]
        fn should_fallback_to_legacy_rdog_toml_when_new_default_file_is_missing() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.create_file(
                    LEGACY_CONFIG_FILE_NAME,
                    r#"[outbound]
enabled = true
host = "127.0.0.1"
port = 4444
shell = "/bin/bash"
"#,
                )?;

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.outbound.port, Some(4444));
                Ok(())
            });
        }

        #[test]
        fn should_load_zenoh_profile_from_environment() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("RDOG_ZENOH__ENABLED", "true");
                jail.set_env("RDOG_ZENOH__NAMESPACE", "lab");
                jail.set_env("RDOG_ZENOH__DAEMON_NAME", "mini-a.lab");
                jail.set_env("RDOG_ZENOH__LISTEN_ENDPOINTS", "[\"tcp/0.0.0.0:7447\"]");
                jail.set_env("RDOG_ZENOH__KEY_INPUT_EVENTS__ENABLED", "true");
                jail.set_env(
                    "RDOG_ZENOH__KEY_INPUT_EVENTS__KEYEXPR",
                    "rdog/lab/daemon/mini-a.lab/member/mini-a.lab/keyinput",
                );

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert!(config.zenoh.enabled);
                assert_eq!(config.zenoh.namespace, "lab");
                assert_eq!(config.zenoh.daemon_name.as_deref(), Some("mini-a.lab"));
                assert_eq!(
                    config.zenoh.listen_endpoints,
                    vec!["tcp/0.0.0.0:7447".to_string()]
                );
                assert!(config.zenoh.key_input_events.enabled);
                assert_eq!(
                    config.zenoh.key_input_events.keyexpr,
                    "rdog/lab/daemon/mini-a.lab/member/mini-a.lab/keyinput"
                );
                Ok(())
            });
        }

        #[test]
        fn should_infer_namespace_from_daemon_name_when_not_explicitly_set() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("RDOG_ZENOH__ENABLED", "true");
                jail.set_env("RDOG_ZENOH__DAEMON_NAME", "mini-a.lab");
                jail.set_env("RDOG_ZENOH__LISTEN_ENDPOINTS", "[\"tcp/0.0.0.0:7447\"]");

                let config = load_daemon_config(None).map_err(to_figment_error)?;

                assert_eq!(config.zenoh.daemon_name.as_deref(), Some("mini-a.lab"));
                Ok(())
            });
        }

        #[test]
        fn should_fail_when_legacy_peer_mode_is_requested() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("RDOG_ZENOH__ENABLED", "true");
                jail.set_env("RDOG_ZENOH__MODE", "peer");
                jail.set_env("RDOG_ZENOH__DAEMON_NAME", "mini-a.lab");
                jail.set_env("RDOG_ZENOH__LISTEN_ENDPOINTS", "[\"tcp/0.0.0.0:7447\"]");

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("`zenoh.mode = \"peer\"` 已废弃"));
                Ok(())
            });
        }

        #[test]
        fn should_fail_when_zenoh_profile_only_has_serial_endpoint() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("RDOG_ZENOH__ENABLED", "true");
                jail.set_env("RDOG_ZENOH__DAEMON_NAME", "mini-a.lab");
                jail.set_env(
                    "RDOG_ZENOH__LISTEN_ENDPOINTS",
                    "[\"serial//dev/ttyFAKE#baudrate=115200\"]",
                );

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err
                    .to_string()
                    .contains("至少需要一个非 serial 的 listen endpoint"));
                Ok(())
            });
        }

        #[test]
        fn should_fail_when_zenoh_name_is_invalid() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("RDOG_ZENOH__ENABLED", "true");
                jail.set_env("RDOG_ZENOH__NAMESPACE", "lab");
                jail.set_env("RDOG_ZENOH__DAEMON_NAME", "Mini A");

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("只允许小写字母"));
                Ok(())
            });
        }

        #[test]
        fn should_fail_when_zenoh_listen_endpoints_contains_empty_string() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("RDOG_ZENOH__ENABLED", "true");
                jail.set_env("RDOG_ZENOH__NAMESPACE", "lab");
                jail.set_env("RDOG_ZENOH__DAEMON_NAME", "mini-a.lab");
                jail.set_env("RDOG_ZENOH__LISTEN_ENDPOINTS", "[\"\"]");

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("listen_endpoints"));
                Ok(())
            });
        }

        #[test]
        fn should_fail_when_key_input_events_are_enabled_without_keyexpr() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("RDOG_ZENOH__ENABLED", "true");
                jail.set_env("RDOG_ZENOH__NAMESPACE", "lab");
                jail.set_env("RDOG_ZENOH__DAEMON_NAME", "mini-a.lab");
                jail.set_env("RDOG_ZENOH__LISTEN_ENDPOINTS", "[\"tcp/0.0.0.0:7447\"]");
                jail.set_env("RDOG_ZENOH__KEY_INPUT_EVENTS__ENABLED", "true");

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("缺少 keyexpr"));
                Ok(())
            });
        }

        #[test]
        fn should_fail_when_key_input_event_keyexpr_is_invalid() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("RDOG_ZENOH__ENABLED", "true");
                jail.set_env("RDOG_ZENOH__NAMESPACE", "lab");
                jail.set_env("RDOG_ZENOH__DAEMON_NAME", "mini-a.lab");
                jail.set_env("RDOG_ZENOH__LISTEN_ENDPOINTS", "[\"tcp/0.0.0.0:7447\"]");
                jail.set_env("RDOG_ZENOH__KEY_INPUT_EVENTS__ENABLED", "true");
                jail.set_env(
                    "RDOG_ZENOH__KEY_INPUT_EVENTS__KEYEXPR",
                    "rdog/lab/**/keyinput",
                );

                let err = load_daemon_config(None).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains("keyexpr 非法"));
                Ok(())
            });
        }

        #[test]
        fn unixpipe_default_should_match_platform_expectation() {
            // macOS / Linux 上 UnixpipeConfig::default().enabled 必须为 true,
            // Windows 上必须为 false。Windows 编译期 `impl Default` 与 unix 不互通,
            // 跨平台 default 值差异是产品契约,本测试锁住。
            #[cfg(unix)]
            {
                let cfg = UnixpipeConfig::default();
                assert!(cfg.enabled, "unix 平台 default 应该启用 unixpipe fast path");
                assert!(!cfg.local_default, "默认不能让任意 daemon 抢占本机默认身份");
                assert!(cfg.local_alias.is_none(), "默认不启用本机别名");
                assert!(
                    cfg.socket_path.is_none(),
                    "未显式给路径时 socket_path 必须为 None"
                );
            }
            #[cfg(windows)]
            {
                let cfg = UnixpipeConfig::default();
                assert!(!cfg.enabled, "Windows 平台 default 必须禁用 unixpipe");
                assert!(!cfg.local_default);
                assert!(cfg.local_alias.is_none());
                assert!(cfg.socket_path.is_none());
            }
        }

        #[test]
        fn zenoh_config_default_should_include_unixpipe_field() {
            // 防止新增字段后忘记在 ZenohConfig::default() 初始化,造成 toml 反序列化缺字段
            // 时静默走错默认值。
            let cfg = ZenohConfig::default();
            assert!(
                !cfg.unixpipe.local_default,
                "default 不能声明本机默认 daemon"
            );
            assert!(cfg.unixpipe.local_alias.is_none());
            // socket_path 在 default 下必然 None。
            assert!(cfg.unixpipe.socket_path.is_none());
            // enabled 跟平台走(已由 unixpipe_default_should_match_platform_expectation 锁住)。
            #[cfg(unix)]
            assert!(cfg.unixpipe.enabled);
            #[cfg(windows)]
            assert!(!cfg.unixpipe.enabled);
        }

        #[test]
        fn validate_unixpipe_config_should_reject_oversized_socket_path() {
            // 96 字节的 path 必须被拒绝(> 95 字节上限)。
            let oversized: String = std::iter::repeat('a').take(96).collect();
            let mut cfg = UnixpipeConfig::default();
            cfg.socket_path = Some(PathBuf::from(oversized));

            let err = validate_unixpipe_config(&cfg).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            assert!(err.to_string().contains("zenoh.unixpipe.socket_path 太长"));
            assert!(err.to_string().contains("96 字节"));
        }

        #[test]
        fn validate_unixpipe_config_should_accept_under_limit_socket_path() {
            // 95 字节正好踩上限,必须能通过(> 95 才会 fail)。
            let at_limit: String = std::iter::repeat('a').take(95).collect();
            let mut cfg = UnixpipeConfig::default();
            cfg.socket_path = Some(PathBuf::from(at_limit));

            validate_unixpipe_config(&cfg).expect("95 字节应该通过");
        }

        #[test]
        fn validate_unixpipe_config_should_reject_invalid_local_alias() {
            let mut cfg = UnixpipeConfig::default();
            cfg.local_alias = Some("bad alias".to_string());

            let err = validate_unixpipe_config(&cfg).unwrap_err();

            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            assert!(err.to_string().contains("local_alias"));
        }

        #[test]
        fn validate_unixpipe_config_should_reject_local_default_when_unixpipe_disabled() {
            let mut cfg = UnixpipeConfig::default();
            cfg.enabled = false;
            cfg.local_default = true;

            let err = validate_unixpipe_config(&cfg).unwrap_err();

            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            assert!(err.to_string().contains("local_default"));
        }

        #[test]
        fn validate_unixpipe_config_should_skip_when_socket_path_is_none() {
            // socket_path == None 时,FIFO base 路径由 daemon 端自动推导。
            let cfg = UnixpipeConfig::default();
            validate_unixpipe_config(&cfg).expect("socket_path=None 时必须通过");
        }
    }

    mod write_example_config_file {
        use super::*;
        use std::fs;

        fn user_config_dir(home: &Path) -> PathBuf {
            home.join(".rdog")
        }

        #[test]
        fn should_create_all_platform_config_templates_in_user_dir_when_files_are_missing() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                let home = point_home_at_jail(jail);
                let user_dir = user_config_dir(&home);

                let paths = write_example_configs_in_place(false).map_err(to_figment_error)?;

                assert_eq!(
                    paths,
                    vec![
                        user_dir.join(WINDOWS_CONFIG_FILE_NAME),
                        user_dir.join(MACOS_CONFIG_FILE_NAME),
                        user_dir.join(LINUX_CONFIG_FILE_NAME),
                    ]
                );
                assert_eq!(
                    fs::read_to_string(user_dir.join(WINDOWS_CONFIG_FILE_NAME))
                        .map_err(to_figment_error)?,
                    WINDOWS_EXAMPLE_CONFIG_TEMPLATE
                );
                assert_eq!(
                    fs::read_to_string(user_dir.join(MACOS_CONFIG_FILE_NAME))
                        .map_err(to_figment_error)?,
                    MACOS_EXAMPLE_CONFIG_TEMPLATE
                );
                assert_eq!(
                    fs::read_to_string(user_dir.join(LINUX_CONFIG_FILE_NAME))
                        .map_err(to_figment_error)?,
                    LINUX_EXAMPLE_CONFIG_TEMPLATE
                );
                Ok(())
            });
        }

        #[test]
        fn should_reject_existing_platform_config_file_without_force() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                let home = point_home_at_jail(jail);
                let user_dir = user_config_dir(&home);
                fs::create_dir_all(&user_dir).map_err(to_figment_error)?;
                fs::write(user_dir.join(WINDOWS_CONFIG_FILE_NAME), "old")
                    .map_err(to_figment_error)?;

                let err = write_example_configs_in_place(false).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::AlreadyExists);
                assert!(err.to_string().contains(".rdog"));
                Ok(())
            });
        }

        #[test]
        fn should_overwrite_existing_platform_config_files_when_force_enabled() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();
                let home = point_home_at_jail(jail);
                let user_dir = user_config_dir(&home);
                fs::create_dir_all(&user_dir).map_err(to_figment_error)?;
                for name in [
                    WINDOWS_CONFIG_FILE_NAME,
                    MACOS_CONFIG_FILE_NAME,
                    LINUX_CONFIG_FILE_NAME,
                ] {
                    fs::write(user_dir.join(name), "old").map_err(to_figment_error)?;
                }

                let paths = write_example_configs_in_place(true).map_err(to_figment_error)?;

                assert_eq!(paths.len(), 3);
                assert_eq!(
                    fs::read_to_string(user_dir.join(WINDOWS_CONFIG_FILE_NAME))
                        .map_err(to_figment_error)?,
                    WINDOWS_EXAMPLE_CONFIG_TEMPLATE
                );
                assert_eq!(
                    fs::read_to_string(user_dir.join(MACOS_CONFIG_FILE_NAME))
                        .map_err(to_figment_error)?,
                    MACOS_EXAMPLE_CONFIG_TEMPLATE
                );
                assert_eq!(
                    fs::read_to_string(user_dir.join(LINUX_CONFIG_FILE_NAME))
                        .map_err(to_figment_error)?,
                    LINUX_EXAMPLE_CONFIG_TEMPLATE
                );
                Ok(())
            });
        }

        #[test]
        fn should_fail_when_home_is_unset() {
            let _cwd_guard = crate::test_support::cwd_test_guard();
            Jail::expect_with(|jail| {
                jail.clear_env();

                let err = write_example_configs_in_place(false).unwrap_err();

                assert_eq!(err.kind(), ErrorKind::NotFound);
                assert!(err.to_string().contains("用户配置目录"));
                Ok(())
            });
        }
    }
}

#[cfg(test)]
mod forward_dial_policy_tests {
    use super::*;

    fn config(
        legacy: Option<bool>,
        policy: Option<ForwardDialPolicy>,
        allow_hosts: &[&str],
    ) -> ForwardConfig {
        ForwardConfig {
            allow_non_loopback_dial: legacy,
            dial_policy: policy,
            allow_hosts: allow_hosts
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn absent_settings_mean_loopback_only() {
        assert_eq!(
            config(None, None, &[]).dial_mode().expect("default"),
            ForwardDialMode::LoopbackOnly
        );
    }

    #[test]
    fn legacy_switch_maps_to_any() {
        assert_eq!(
            config(Some(true), None, &[])
                .dial_mode()
                .expect("legacy on"),
            ForwardDialMode::Any
        );
        assert_eq!(
            config(Some(false), None, &[])
                .dial_mode()
                .expect("legacy off"),
            ForwardDialMode::LoopbackOnly
        );
    }

    #[test]
    fn contradictory_switches_are_a_config_error() {
        for (legacy, policy) in [
            (true, ForwardDialPolicy::LoopbackOnly),
            (true, ForwardDialPolicy::AllowHosts),
            (false, ForwardDialPolicy::Any),
            (false, ForwardDialPolicy::AllowHosts),
        ] {
            let err = config(Some(legacy), Some(policy), &["10.0.0.0/8"])
                .dial_mode()
                .expect_err("矛盾配置必须报错, 不许静默取其一");
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            assert!(
                err.to_string().contains("allow_non_loopback_dial")
                    && err.to_string().contains("dial_policy"),
                "错误必须点名两个键: {err}"
            );
        }
        // 语义一致的组合照常可用。
        assert_eq!(
            config(Some(true), Some(ForwardDialPolicy::Any), &[])
                .dial_mode()
                .expect("consistent"),
            ForwardDialMode::Any
        );
        assert_eq!(
            config(Some(false), Some(ForwardDialPolicy::LoopbackOnly), &[])
                .dial_mode()
                .expect("consistent"),
            ForwardDialMode::LoopbackOnly
        );
    }

    #[test]
    fn allow_hosts_needs_the_matching_policy() {
        let err = config(Some(true), None, &["10.0.0.0/8"])
            .dial_mode()
            .expect_err("allow_hosts 配在 any 上会被静默忽略");
        assert!(err.to_string().contains("allow_hosts"), "{err}");

        let err = config(None, Some(ForwardDialPolicy::AllowHosts), &[])
            .dial_mode()
            .expect_err("空白名单等于全部拒绝");
        assert!(err.to_string().contains("allow_hosts"), "{err}");

        let err = config(None, Some(ForwardDialPolicy::AllowHosts), &["not-an-ip"])
            .dial_mode()
            .expect_err("写错的网段要报错");
        assert!(err.to_string().contains("not-an-ip"), "{err}");
    }

    #[test]
    fn allow_hosts_parses_single_ips_and_cidrs() {
        let ForwardDialMode::AllowHosts(patterns) = config(
            None,
            Some(ForwardDialPolicy::AllowHosts),
            &["10.0.0.0/8", "192.168.5.7", "fd00::/8"],
        )
        .dial_mode()
        .expect("valid") else {
            panic!("expected allow_hosts");
        };
        assert_eq!(patterns.len(), 3);
        assert!(patterns[0].matches("10.1.2.3".parse().expect("ip")));
        assert!(!patterns[0].matches("11.1.2.3".parse().expect("ip")));
        // 单个 IP = /32
        assert!(patterns[1].matches("192.168.5.7".parse().expect("ip")));
        assert!(!patterns[1].matches("192.168.5.8".parse().expect("ip")));
        // v6 前缀
        assert!(patterns[2].matches("fd12::1".parse().expect("ip")));
        assert!(!patterns[2].matches("fe80::1".parse().expect("ip")));
        // 族不同不匹配
        assert!(!patterns[0].matches("fd12::1".parse().expect("ip")));
    }
}
