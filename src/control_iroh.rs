use std::{
    collections::HashMap,
    fs::{File, OpenOptions, TryLockError},
    future::Future,
    io::{self, BufReader, Read},
    net::{IpAddr, SocketAddr, SocketAddrV4},
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use n0_future::StreamExt;

use iroh::{
    endpoint::{
        presets, Connection, ConnectionError, LocalTransportAddr, PortmapperConfig, RecvStream,
        SendStream,
    },
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr,
};
use iroh_relay::{server, tls::CaTlsConfig, RelayConfig, RelayMap, RelayQuicConfig};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    runtime::{Builder, Handle, Runtime},
    sync::{oneshot, watch, Semaphore},
    task::JoinSet,
    time::{timeout, timeout_at},
};

use crate::{
    bulk_path::{BulkDecision, PathCapability, PathClass, UploadPolicy},
    control_core::execute_ping,
    control_file_transfer::{OwnerLease, TransferOwner},
    control_protocol::{parse_control_line, ControlCommand, ControlParseResult, ControlRequest},
    control_session::ControlPeerSession,
    control_transport::ControlTransport,
};

pub(crate) mod admission;

pub(crate) mod peers;

mod roaming;

#[cfg(test)]
mod mapping_tests;

pub(crate) mod mapping;

#[cfg(all(test, target_os = "linux"))]
mod fixtures;

#[cfg(all(test, target_os = "linux"))]
mod lifecycle_tests;

#[cfg(test)]
mod profile_tests;

#[cfg(test)]
mod registry_tests;

#[cfg(test)]
mod frame_tests;

#[cfg(test)]
mod bulk_tests;

#[cfg(test)]
mod lane_runtime_tests;

#[cfg(test)]
mod direct_probe_tests;

#[cfg(test)]
mod relay_ledger_tests;

#[cfg(test)]
mod bulk_prewarm_tests;

#[cfg(test)]
mod readonly_tests {
    #[test]
    fn default_iroh_gate_admits_only_ping() {
        assert!(super::readonly_request("@ping").is_ok());
        for line in ["@window-find", "@capabilities", "ls -la"] {
            let err = super::readonly_request(line).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{line}");
            assert_eq!(err.to_string(), "iroh_readonly_ping_required", "{line}");
        }
        let open = crate::pty_control::render_pty_open_line(&["python3".into()], 80, 24).unwrap();
        let err = super::readonly_request(&open).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(err.to_string(), "iroh_readonly_ping_required");
    }

    #[test]
    fn default_iroh_gate_refuses_bulk_with_the_path_pin_code() {
        // 默认 lane 没有租约与主体判定 (裁定 F), 所以 bulk 只走准入 lane。这里的拒码是
        // **能力事实**: 换一条承载 bulk 的通道, 而不是"这条策略不许"。
        for line in [
            r#"@put-file:{"transfer_id":"t","path":"/tmp/a","size":1,"resume":false}"#,
            r#"@get-file:{"transfer_id":"t","path":"/tmp/a"}"#,
            r#"@file-chunk:{"transfer_id":"t","offset":0,"data":""}"#,
            r#"@file-end:{"transfer_id":"t","sha256":""}"#,
            r#"@file-read:{"transfer_id":"t","offset":0,"length":1}"#,
            r#"@file-cancel:{"transfer_id":"t"}"#,
            "@file-list",
        ] {
            let err = super::readonly_request(line).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{line}");
            assert_eq!(
                err.to_string(),
                crate::bulk_path::IROH_BULK_PATH_PIN_UNAVAILABLE,
                "{line}"
            );
        }
    }

    #[test]
    fn the_default_lane_declares_that_it_neither_pins_nor_checks() {
        // 拒绝码必须由声明查表得出, 不是手写字符串: 把声明改成"逐 chunk 检查", 这条
        // lane 就会开始按路径类别判定 —— 那是另一件事, 得有租约面才谈得上 (裁定 F)。
        let declared = super::DEFAULT_LANE_PATH_CAPABILITY;
        assert!(declared.path_aware);
        assert!(!declared.bulk_path_pin);
        assert!(!declared.bulk_path_checked_per_chunk);
        assert_eq!(
            super::default_lane_bulk_refusal(),
            crate::bulk_path::IROH_BULK_PATH_PIN_UNAVAILABLE
        );
    }

    #[test]
    fn one_shot_entry_still_refuses_bulk() {
        // `run_control` 发一行、只认 pong: 一次 bulk 尝试要 open / chunk / end 多行,
        // 这条入口给不了, 所以它连 `@put-file` 都不收。
        let err = super::ping_request(
            r#"@put-file:{"transfer_id":"t","path":"/tmp/a","size":1,"resume":false}"#,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(err.to_string(), "iroh_readonly_ping_required");
        assert!(super::ping_request("@ping").is_ok());
    }
}

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;
/// The CA roots and relay mode an endpoint dials its relay with.
type RelayTransport = (CaTlsConfig, RelayMode);
const DIRECTORY_ALPN: &[u8] = b"rdog/iroh-directory/1";
const CONTROL_ALPN: &[u8] = b"rdog/iroh-readonly/1";
const DIRECT_PROBE_ALPN: &[u8] = b"rdog/iroh-direct-ping/1";
const DIRECT_PROBE_RETURN_ALPN: &[u8] = b"rdog/iroh-direct-ping-return/1";
const IO: Duration = Duration::from_secs(3);
const CONNECT: Duration = Duration::from_secs(7);
const MIN_DIRECT_CONNECT: Duration = Duration::from_secs(1);
const MAX_DIRECT_CONNECT: Duration = Duration::from_secs(30);
// A relay candidate brings its home connection up first, so it needs a budget
// that covers that hop as well as the connection made through it.
const RELAY_CONNECT: Duration = Duration::from_secs(20);
// The directory hop sits on the lease's critical path: a daemon registers and
// then renews every `RENEW`, so a directory call that ran longer than
// `LEASE - RENEW` would let the lease expire while it was still in flight and
// deny every peer in the meantime. It is deliberately shorter than `RELAY_CONNECT`.
const DIRECTORY_CONNECT: Duration = Duration::from_secs(8);
const LEASE: Duration = Duration::from_secs(15);
const RENEW: Duration = Duration::from_secs(5);
const MAX_DIRECTORY: usize = 2048;
const MAX_DIRECTORY_LIST: usize = 4 * 1024 * 1024;
const MAX_SESSIONS: usize = 16;
const MAX_DIRECT_PROBES: usize = 4;
const DENIED: &str = "iroh_target_denied";
const DENIED_CODE: u32 = 43;
const DIRECT_PROBE_BUSY_CODE: u32 = 45;
/// This endpoint carries a directory *client*: a peer asking it for a lookup is
/// refused with its own code, not a target denial it would misread.
const UNSERVED: &str = "iroh_directory_alpn_unserved";
const UNSERVED_CODE: u32 = 44;
/// 已准入 lane 结束时记一行关闭原因: 连接真关了的时刻才是"这条 lane 没了"的事实, 不用猜。
const LANE_CLOSED: &str = "iroh_lane_closed";
/// One budget for a signal-driven shutdown, shared by the accept loop's drain and
/// the renewal task, so a SIGTERM costs this much and not this much per side.
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);
/// How often the WAN address is looked up again, independently of the lease.
const ADDRESS_REFRESH: Duration = Duration::from_secs(60);
/// Rounds in a row with no answer before the candidate comes down. The lease
/// stays ours until it expires either way.
const UNANSWERED_LIMIT: u8 = 3;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RendezvousConfig {
    key_file: PathBuf,
    bind: SocketAddr,
    relay_http: SocketAddr,
    relay_https: SocketAddr,
    qad: SocketAddr,
    relay_cert: PathBuf,
    relay_key: PathBuf,
    registrations: HashMap<String, EndpointId>,
    lookups: Vec<EndpointId>,
    #[serde(default)]
    routable: bool,
    /// Address handed to peers in the relay URL when it differs from the bound
    /// one, which is the case whenever the public address sits on a NAT device
    /// (a 1:1 NAT EIP cannot be bound locally at all).
    #[serde(default)]
    advertise: Option<std::net::IpAddr>,
    /// Publish the directory endpoint on this relay, so a peer that cannot reach
    /// `bind` still has an address to dial it through.
    #[serde(default)]
    directory_relay: Option<DirectoryRelay>,
    /// The relay a registration must carry when its data path uses a relay other
    /// than the one this rendezvous advertises — a daemon behind NAT whose lane
    /// runs over a public relay, for instance. Omitted, the advertised relay is
    /// the one registration has to match.
    #[serde(default)]
    registry_relay: Option<RelayUrl>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Directory {
    id: EndpointId,
    #[serde(default)]
    addr: Option<SocketAddr>,
    /// Reach the directory through `relay` instead of dialling `addr`. A host
    /// behind NAT has no inbound address to publish, so the relay is the only
    /// address a peer can hand out for it.
    #[serde(default)]
    via_relay: bool,
    #[serde(default)]
    relay: Option<DirectoryRelay>,
}

/// The relay that carries directory traffic. `root_cert` names the CA chain that
/// verifies it and is required: nothing here falls back to public WebPKI, so a
/// public relay needs its root bundle handed in as `root_cert`.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct DirectoryRelay {
    url: RelayUrl,
    /// The CA chain that verifies this relay. It is required, not optional: naming
    /// the anchor is what lets a shared endpoint accept public WebPKI roots
    /// alongside the lane's pinned chain, so trust is never widened by merely
    /// flipping `via_relay` on.
    root_cert: PathBuf,
}

/// Where a directory is dialled, and the relay that carries the dial when the
/// directory has no address of its own.
#[derive(Clone)]
struct DirectoryDial {
    addr: EndpointAddr,
    relay: Option<DirectoryRelay>,
}

impl Directory {
    fn dial(&self, routable: bool) -> Result<DirectoryDial> {
        match (self.via_relay, &self.relay, self.addr) {
            (true, Some(_), Some(_)) => Err(
                "iroh directory profile names both `addr` and `via_relay`; dial one of them".into(),
            ),
            (true, Some(relay), None) => Ok(DirectoryDial {
                addr: EndpointAddr::from_parts(self.id, [TransportAddr::Relay(relay.url.clone())]),
                relay: Some(DirectoryRelay {
                    url: relay.url.clone(),
                    root_cert: relay.root_cert.clone(),
                }),
            }),
            (true, None, _) => Err("iroh directory `via_relay` requires a `relay`".into()),
            (false, Some(_), _) => {
                Err("iroh directory `relay` is only read with `via_relay`".into())
            }
            (false, None, Some(addr)) => Ok(DirectoryDial {
                addr: EndpointAddr::from_parts(
                    self.id,
                    [TransportAddr::Ip(network(addr, routable)?)],
                ),
                relay: None,
            }),
            (false, None, None) => {
                Err("iroh directory profile requires `addr`, or `via_relay` with `relay`".into())
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Relay {
    url: RelayUrl,
    qad_port: u16,
    root_cert: PathBuf,
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(untagged)]
enum DaemonBind {
    Socket(SocketAddr),
    Mode(BindMode),
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
enum BindMode {
    Auto,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DaemonConfig {
    key_file: PathBuf,
    directory: Directory,
    relay: Relay,
    name: String,
    allow: Vec<EndpointId>,
    #[serde(default)]
    routable: bool,
    #[serde(default)]
    gateway_port_mapping: bool,
    #[serde(default)]
    bind: Option<DaemonBind>,
    #[serde(default)]
    policy_file: Option<PathBuf>,
    #[serde(default)]
    probe_direct_via_relay: bool,
    #[serde(default)]
    frame_timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientConfig {
    key_file: PathBuf,
    directory: Directory,
    relay: Relay,
    path: Option<Route>,
    #[serde(default)]
    probe_direct_via_relay: bool,
    #[serde(default)]
    bulk_prewarm: bool,
    #[serde(default)]
    direct_connect_timeout_ms: Option<u64>,
    #[serde(default)]
    routable: bool,
    #[serde(default)]
    bind: Option<SocketAddr>,
    #[serde(default)]
    lease_ttl_ms: Option<u64>,
    #[serde(default)]
    frame_timeout_ms: Option<u64>,
}

impl DaemonConfig {
    fn fixed_bind(&self) -> Result<Option<SocketAddr>> {
        match self.bind {
            Some(DaemonBind::Mode(BindMode::Auto)) => {
                if !self.routable || self.gateway_port_mapping {
                    return Err(
                        "iroh bind:auto requires routable mode without gateway_port_mapping".into(),
                    );
                }
                if matches!(self.relay.url.host(), Some(url::Host::Ipv6(_))) {
                    return Err(
                        "iroh bind:auto requires an IPv4 route to the configured relay".into(),
                    );
                }
                Ok(None)
            }
            Some(DaemonBind::Socket(addr)) => bind_addr(Some(addr), self.routable).map(Some),
            None => bind_addr(None, self.routable).map(Some),
        }
    }

    fn check_gateway_port_mapping(&self) -> Result<()> {
        if self.gateway_port_mapping && !self.routable {
            return Err("iroh gateway_port_mapping requires routable mode".into());
        }
        Ok(())
    }

    fn frame_timeout(&self) -> Duration {
        self.frame_timeout_ms.map_or(IO, Duration::from_millis)
    }

    fn check_frame_budget(&self) -> Result<()> {
        frame_budget(self.frame_timeout_ms).map(|_| ())
    }
}

impl ClientConfig {
    fn path(&self) -> Result<Route> {
        self.path.ok_or_else(|| "iroh profile requires path".into())
    }

    fn direct_connect_budget(&self) -> Result<Duration> {
        let budget = self
            .direct_connect_timeout_ms
            .map_or(CONNECT, Duration::from_millis);
        if !(MIN_DIRECT_CONNECT..=MAX_DIRECT_CONNECT).contains(&budget) {
            return Err(format!(
                "iroh direct_connect_timeout_ms must be between {} and {} ms",
                MIN_DIRECT_CONNECT.as_millis(),
                MAX_DIRECT_CONNECT.as_millis(),
            )
            .into());
        }
        Ok(budget)
    }

    fn frame_timeout(&self) -> Duration {
        self.frame_timeout_ms.map_or(IO, Duration::from_millis)
    }

    fn check_frame_budget(&self) -> Result<()> {
        frame_budget(self.frame_timeout_ms).map(|_| ())
    }

    fn ping_direct_budget(&self) -> Result<Duration> {
        self.check_frame_budget()?;
        let direct_budget = self.direct_connect_budget()?;
        let path = self.path()?;
        if self.probe_direct_via_relay && (!self.routable || path != Route::Direct) {
            return Err(
                "iroh probe_direct_via_relay requires routable mode and path=direct".into(),
            );
        }
        Ok(direct_budget)
    }
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Route {
    Direct,
    Relay,
    /// Try a direct path first and fall back to the configured relay; the path
    /// that actually carried the session is what the CLI reports.
    Auto,
}

impl Route {
    fn label(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Relay => "relay",
            Self::Auto => "auto",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, tag = "op", rename_all = "snake_case")]
enum DirectoryRequest {
    Register {
        name: String,
        addr: EndpointAddr,
        /// The registration's generation. A directory accepts a write only when
        /// it is at least as new as what it already holds for that name, so a
        /// slow write that left before a withdrawal cannot arrive after it and
        /// bring the old candidate back. Peers that predate the field send
        /// nothing, and are treated as the current generation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
    },
    Lookup {
        name: String,
    },
    List,
}

impl DirectoryRequest {
    fn reply_limit(&self) -> usize {
        match self {
            Self::List => MAX_DIRECTORY_LIST,
            _ => MAX_DIRECTORY,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, tag = "status", rename_all = "snake_case")]
enum DirectoryReply {
    Registered,
    Found { addr: EndpointAddr },
    List { entries: Vec<DirectoryEntry> },
    Rejected { reason: String },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DirectoryEntry {
    name: String,
    endpoint_id: EndpointId,
    relay: RelayUrl,
    candidates: Vec<SocketAddr>,
    generation: Option<u64>,
    lease_remaining_ms: u64,
}

fn profile<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let mut bytes = Vec::new();
    // 读失败要说清是**哪个** profile: 一个 iroh 命令要同时读 profile 与 key 文件, 只说
    // "No such file" 时调用方分不出缺的是哪一个。
    File::open(path)
        .and_then(|file| file.take(65537).read_to_end(&mut bytes).map(|_| ()))
        .map_err(|err| format!("iroh profile {path:?} 读不出来: {err}"))?;
    if bytes.len() > 65536 {
        return Err("iroh profile exceeds 64 KiB".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid iroh JSON profile".into())
}

fn identity(path: &Path) -> Result<SecretKey> {
    let mut bytes = Vec::new();
    File::open(path)?.take(33).read_to_end(&mut bytes)?;
    let fixed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "invalid iroh identity material")?;
    Ok(SecretKey::from_bytes(&fixed))
}

struct RelayClientLock {
    relay: RelayUrl,
    _file: File,
}

fn relay_client_lock(
    key: &SecretKey,
    relay: &RelayUrl,
    exclusive: bool,
) -> Result<RelayClientLock> {
    let root = crate::config::resolve_user_config_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("rdog"));
    let dir = root.join("iroh-relay-locks");
    std::fs::create_dir_all(&dir)?;
    let hash = Sha256::digest(relay.as_str().as_bytes());
    let path = dir.join(format!("{}-{hash:x}.lock", key.public()));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let locked = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match locked {
        Ok(()) => Ok(RelayClientLock {
            relay: relay.clone(),
            _file: file,
        }),
        Err(TryLockError::WouldBlock) => Err(format!(
            "iroh_relay_identity_busy: peer={} relay={relay}",
            key.public()
        )
        .into()),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

fn loopback(addr: SocketAddr) -> Result<SocketAddr> {
    if !addr.ip().is_loopback() || !addr.is_ipv4() {
        return Err("P1 iroh requires IPv4 loopback".into());
    }
    Ok(addr)
}

fn network(addr: SocketAddr, routable: bool) -> Result<SocketAddr> {
    if !routable {
        return loopback(addr);
    }
    let unusable = match addr.ip() {
        std::net::IpAddr::V4(ip) => ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast(),
        std::net::IpAddr::V6(ip) => ip.is_unspecified() || ip.is_multicast(),
    };
    if unusable {
        return Err("iroh routable profile requires an explicit address".into());
    }
    Ok(addr)
}

/// A relay URL plus its QAD port. The explicit-port rule is not a security property:
/// it exists because a self-hosted relay listens on a random port, so the profile
/// has to say which one. A public relay listens on the default 443, and `RelayUrl`
/// normalizes that away, so demanding an explicit port there would refuse the only
/// spelling a standard public relay can have. HTTPS and a non-zero QAD port stay
/// required in both profiles, and the loopback profile keeps the explicit port.
fn relay_allowed(url: &RelayUrl, qad_port: u16, routable: bool) -> Result<()> {
    let https = url.scheme() == "https" && qad_port != 0;
    if !routable {
        if !https || url.port().is_none() || url.host_str() != Some("127.0.0.1") {
            return Err("P1 iroh requires an explicit HTTPS loopback relay and QAD port".into());
        }
        return Ok(());
    }
    if !https || url.host_str().is_none() {
        return Err(
            "iroh routable profile requires an HTTPS relay host and a non-zero QAD port".into(),
        );
    }
    Ok(())
}

/// A candidate a remote peer can dial. Routable profiles never publish loopback:
/// a peer dialling `127.0.0.1` only reaches itself, so the attempt is wasted and
/// the failure it produces misleads whoever reads the log.
fn candidate_ok(addr: SocketAddr, routable: bool) -> Result<SocketAddr> {
    let addr = network(addr, routable)?;
    if routable && addr.ip().is_loopback() {
        return Err("iroh routable profile never publishes a loopback candidate".into());
    }
    Ok(addr)
}

/// Binds may name the wildcard address under a routable profile: the socket is
/// this machine's own and is never published, so it can follow whatever address
/// the machine currently has. Published addresses still go through `network`,
/// which keeps a registration's candidates real.
fn bindable(addr: SocketAddr, routable: bool) -> Result<SocketAddr> {
    if routable && addr.ip().is_unspecified() {
        return Ok(addr);
    }
    network(addr, routable)
}

/// Resolve a profile's `bind`. Under a routable profile an omitted bind — or the
/// explicit `0.0.0.0:0` — means the wildcard socket, so a machine that changes
/// networks does not need a new profile. A wildcard with a fixed port stays
/// refused instead of quietly dropping the port, and the loopback profile keeps
/// its P1 loopback socket.
fn bind_addr(bind: Option<SocketAddr>, routable: bool) -> Result<SocketAddr> {
    let wildcard = bind.map_or(true, |addr| addr.ip().is_unspecified() && addr.port() == 0);
    if routable && wildcard {
        return Ok(SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            0,
        ));
    }
    network(
        bind.unwrap_or_else(|| "127.0.0.1:0".parse().unwrap()),
        routable,
    )
}

fn name_valid(name: &str) -> bool {
    let Some((namespace, daemon)) = name.split_once('/') else {
        return false;
    };
    [namespace, daemon].into_iter().all(|part| {
        (1..=64).contains(&part.len())
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    })
}

/// 未开准入策略的默认 lane 的请求门禁: 只收 `@ping`。
///
/// bulk 只走**准入** lane (daemon profile 给了 `policy_file`) —— 那条路径上有租约与主体
/// 判定, 不带策略的入口没有。所以这里对 bulk 回的是**能力码**(由本 lane 的能力声明查表
/// 得出, 见 `default_lane_bulk_refusal`), 而不是通用的"只许 ping": 前者告诉调用方换一条
/// 承载 bulk 的通道, 后者只说这条不许。
fn readonly_request(line: &str) -> io::Result<ControlRequest> {
    match parse_control_line(line)? {
        ControlParseResult::Control(request) if matches!(request.command, ControlCommand::Ping) => {
            Ok(request)
        }
        ControlParseResult::Control(request)
            if crate::control_core::is_file_transfer_command(&request.command) =>
        {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                default_lane_bulk_refusal(),
            ))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "iroh_readonly_ping_required",
        )),
    }
}

/// 一次性入口 (`run_control`, 客户端发一行、只认 `pong`) 的请求门禁。
///
/// 这条入口只发一行, 而一次 bulk 尝试是 open / chunk / end 多行, 所以它连 `@put-file`
/// 都不收。它和 `readonly_request` 的区别不是能力, 是"这条入口只问一次"。
fn ping_request(line: &str) -> io::Result<ControlRequest> {
    match parse_control_line(line)? {
        ControlParseResult::Control(request) if matches!(request.command, ControlCommand::Ping) => {
            Ok(request)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "iroh_readonly_ping_required",
        )),
    }
}

/// 默认 lane 的能力声明: 有 relay 跳, **既钉不住也不逐 chunk 检查** ⇒ 不承载 bulk。
///
/// 这是适配器声明, 不是策略开关: 不带 `policy_file` 的入口没有租约与主体判定, 它就没有
/// 让 bulk 字节上线的授权面。
const DEFAULT_LANE_PATH_CAPABILITY: PathCapability = PathCapability::PATH_AWARE_UNPINNED;

/// 准入 lane 的能力声明: 有 relay 跳, 传输层**钉不住**, 应用层在 open 与每个 chunk 边界
/// 各检查一次 (`BulkPathGate`)。
///
/// 刻意**不是** `PATH_AWARE_PINNED`: `conn.paths()` 是事后快照, 它禁不了 QUIC 的路径迁移,
/// 也看不见排队/重传里改走 relay 的字节 (§3.5 的两条 pin 义务)。把逐 chunk 检查登记成 pin,
/// 就是拿"每个边界上都直连"去顶替"边界之间不会改路"。真做传输层 pin 另开票。
const ADMITTED_LANE_PATH_CAPABILITY: PathCapability = PathCapability::PATH_AWARE_CHECKED_PER_CHUNK;

/// 默认 lane 拒绝 bulk 的码: 查自己声明的能力, 不手写字符串。
fn default_lane_bulk_refusal() -> &'static str {
    match crate::bulk_path::decide(DEFAULT_LANE_PATH_CAPABILITY, PathClass::Unknown, false) {
        BulkDecision::Refused(code) => code,
        // 走到这里说明判定表把"既不钉也不查"改成了放行 —— 但这条 lane 仍然不承载 bulk:
        // 拒绝依据是**授权面**(没有租约与主体判定), 不是判定表结果。今天两者恰好同码。
        BulkDecision::Allowed => crate::bulk_path::IROH_BULK_PATH_PIN_UNAVAILABLE,
    }
}

/// 读路径的有界重试: 握手刚完成时路径可能还没就绪, **一次**读不出不等于"问不到类别"。
///
/// 与客户端 `await_route` 同形 (20 × 50ms); 重试穷尽才 fall back `Unknown` (fail-closed)。
const PATH_SAMPLE_ATTEMPTS: usize = 20;
const PATH_SAMPLE_STEP: Duration = Duration::from_millis(50);

/// 门禁读路径的采样面: 生产上读这条 iroh 连接**此刻**选中的路径。
///
/// `Script` 只给测试用 —— 回环拓扑上 `route` 只会给出 `direct`, 另外三种读数
/// (relay / 读不出 / 先 direct 后掉 relay) 在回环里造不出来, 而它们正是门禁的
/// 主体。把读数做成可按顺序钉住的, 而不是把判定逻辑抄第二份进测试。
enum PathSampler<'a> {
    Lane {
        conn: &'a Connection,
        routable: bool,
        /// 这条连接的路径事件台账; `None` = 没订阅 (结论只会更保守)。
        ledger: Option<&'a RelayLedger>,
    },
    #[cfg(test)]
    Script {
        readings: Mutex<Vec<PathClass>>,
        /// 每次 `relay_read()` 取一个读数; `None` = 这一读"读不到" (用来钉住"未采样不是零")。
        relay: Mutex<Vec<Option<RelayReading>>>,
        /// 钉住"这条连接上发生过迁移": 生产侧由 [`RelayLedger`] 的 `SelectedRelay` 置位。
        migrated: Mutex<bool>,
    },
}

/// 本端 iroh 连接上**被归类为 relay** 的那些 path 的累计收发字节 (§4.1/§4.2)。
///
/// `relay_paths` 是采样时在场的 relay path 标识。括号采样用它做一件必须做的事: `PathList` 只保留
/// **未关闭**的 path, 一次在 `before` 时在场、`after` 前关掉的 relay path, 它的字节已经从快照里
/// 消失 —— 那种读数是"少算了", 与前一次读数相减会得到一个假的零。所以在场集合对不上时整份读数作废
/// (`None`), 不是拿剩下的 path 凑一个数。
/// 一条连接生命周期内的 relay path 台账, 由 [`Connection::path_events`] 驱动 (RAI-501)。
///
/// 它回答两个 `paths()` 答不了的问题:
///
/// 1. **在括号内部开了又关的 relay path 走了多少字节**. `PathList` 只保留未关闭的 path, 这种 path
///    在 `before` 与 `after` 两个快照里都不存在 —— §4.3 曾如实登记"这条检测不出来"。iroh 1.4.1 的
///    [`PathEvent::Closed`] 把关闭时刻的最终统计内联交出, 所以现在这类字节可以入账, 而不是让整份
///    读数作废。
/// 2. **数据路径有没有被切到 relay**. `paths()` 是事后快照, 采样点之间的迁移它看不见; 事件流是
///    连续的, `PathEvent::Selected` 落在 relay 上就说明排队与重传的字节可能已经改走 relay ——
///    这正是 `bulk_path_pin=false` 至今无法否认的那一格 (§3.5)。
///
/// **它不是 pin**: 事件只能"事后知道并拒绝继续", 不能禁止迁移发生, 也拦不住迁移瞬间在途的字节。
/// 所以台账让结论更保守 (`relay` 而不是 `direct`), 不让 `bulk_path_pin` 变真。
pub(crate) struct RelayLedger {
    state: Mutex<RelayLedgerState>,
}

#[derive(Default)]
struct RelayLedgerState {
    /// 已关闭 relay path 的最终 `(tx, rx)`, 键与 [`RelayReading::relay_paths`] 同一格式。
    closed: std::collections::BTreeMap<String, (u64, u64)>,
    /// 数据路径曾被选中为 relay。
    migrated_to_relay: bool,
    /// 事件流丢过事件 (`PathEvent::Lagged`)。丢掉的可能是关闭或迁移, 此后不能再断言"没有迁移",
    /// 也不能断言"关闭的 path 都入了账" —— 读数因此只保留"至少看到了什么", 结算按作废处理。
    lagged: bool,
}

/// 台账对一次事件的处理。与 iroh 的 `PathEvent` 一一对应, **测试直接喂这个**: `PathEvent` 的变体
/// 都是 `#[non_exhaustive]` 且字段私有, 造不出来。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathEventRecord {
    Closed { key: String, tx: u64, rx: u64 },
    SelectedRelay,
    Lagged,
}

impl Default for RelayLedger {
    fn default() -> Self {
        Self {
            state: Mutex::new(RelayLedgerState::default()),
        }
    }
}

impl RelayLedger {
    /// 订阅这条连接的路径事件流并开始记账。
    ///
    /// 没有运行时 (同步测试、纯同步入口) 时不订阅: 台账保持空, 读数退回"只看当前快照"的老口径,
    /// 结论只会更保守 (`null` 而不是 0), 不会变宽松。
    pub(crate) fn start(conn: &Connection) -> Arc<Self> {
        let ledger = Arc::new(Self::default());
        let Ok(handle) = Handle::try_current() else {
            return ledger;
        };
        let mut events = conn.path_events();
        let sink = Arc::clone(&ledger);
        handle.spawn(async move {
            while let Some(event) = events.next().await {
                sink.record(&event);
            }
        });
        ledger
    }

    fn record(&self, event: &iroh::endpoint::PathEvent) {
        use iroh::endpoint::PathEvent;
        match event {
            PathEvent::Closed {
                id,
                remote_addr,
                last_stats,
                ..
            } => self.apply(PathEventRecord::Closed {
                key: format!("{id:?}@{remote_addr}"),
                tx: last_stats.udp_tx.bytes,
                rx: last_stats.udp_rx.bytes,
            }),
            // 只有 relay 落选能证明"数据路径切到了 relay"; 直连被选中不撤销已经发生过的那次。
            PathEvent::Selected { remote_addr, .. } if remote_addr.is_relay() => {
                self.apply(PathEventRecord::SelectedRelay)
            }
            PathEvent::Lagged { .. } => self.apply(PathEventRecord::Lagged),
            _ => {}
        }
    }

    pub(crate) fn apply(&self, event: PathEventRecord) {
        let mut state = self.state.lock().expect("relay ledger poisoned");
        match event {
            PathEventRecord::Closed { key, tx, rx } => {
                state.closed.insert(key, (tx, rx));
            }
            PathEventRecord::SelectedRelay => state.migrated_to_relay = true,
            PathEventRecord::Lagged => state.lagged = true,
        }
    }

    /// 数据路径是否**曾**被选中为 relay。sticky: 一次迁移之后翻回直连也不复位 —— 迁移那一段时间
    /// 里在途的字节已经无法从任何快照里归属。
    pub(crate) fn migrated_to_relay(&self) -> bool {
        self.state
            .lock()
            .expect("relay ledger poisoned")
            .migrated_to_relay
    }

    /// 事件流丢过事件: 关闭的 path 可能没入账, 所以读数作废 (`None`), 不是"少算一点"。
    pub(crate) fn lagged(&self) -> bool {
        self.state.lock().expect("relay ledger poisoned").lagged
    }

    /// 已关闭 relay path 的 `(tx 合计, rx 合计, 键集合)`。
    fn closed_totals(&self) -> (u64, u64, Vec<String>) {
        let state = self.state.lock().expect("relay ledger poisoned");
        let mut tx = 0;
        let mut rx = 0;
        let mut keys = Vec::with_capacity(state.closed.len());
        for (key, (seen_tx, seen_rx)) in state.closed.iter() {
            tx += *seen_tx;
            rx += *seen_rx;
            keys.push(key.clone());
        }
        (tx, rx, keys)
    }

    fn is_closed(&self, key: &str) -> bool {
        self.state
            .lock()
            .expect("relay ledger poisoned")
            .closed
            .contains_key(key)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelayReading {
    pub(crate) tx: u64,
    pub(crate) rx: u64,
    /// 在场 relay path 的标识, 形如 `PathId(3)@relay:https://relay.example:443/`。
    ///
    /// **唯一性来自 `PathId`, 可读性来自地址**。只用地址是不够的: relay path 关闭后以同一
    /// `RelayUrl` 重建是 iroh 的正常事件, 新 path 是新 `PathId`、计数从 0 起, 而地址字符串一模一样 ——
    /// 只看地址会把"换了条 path"读成"同一条 path 还在", 于是 `before > after` 那两个数自己打架,
    /// 相减却得到一个漂亮的零。
    pub(crate) relay_paths: Vec<String>,
}

impl RelayReading {
    /// 从一次 `Connection::paths()` 快照 + 连接台账算本端 relay 累计字节。
    ///
    /// `PathList` 是调用时刻的快照; 枚举本身不会失败, 失败的是"一条 path 都没有" (连接刚关/
    /// 还没选路) —— 那种情况没有可用的字节读数, 所以是 `None`, 不是 `Some(0)`。
    ///
    /// 有台账时, 总数 = 当前未关闭的 relay path (快照读) + 已关闭 relay path 的最终统计 (台账读)。
    /// 已经关闭的那条 id 不会重新出现在快照里, 所以两半不重不漏。台账丢过事件 (`Lagged`) 时整份
    /// 作废: 那意味着可能有一条关闭的 relay path 的字节没入账, 少算出来的差值会被读成"零"。
    fn read(paths: &iroh::endpoint::PathList<'_>, ledger: Option<&RelayLedger>) -> Option<Self> {
        let mut reading = Self {
            tx: 0,
            rx: 0,
            relay_paths: Vec::new(),
        };
        let mut seen_any = false;
        for path in paths.iter() {
            seen_any = true;
            if !path.is_relay() {
                continue;
            }
            let key = format!("{:?}@{}", path.id(), path.remote_addr());
            // 台账里已有这条的**最终**统计: 不在快照与台账之间重复计一次。
            if ledger.is_some_and(|ledger| ledger.is_closed(&key)) {
                continue;
            }
            let stats = path.stats();
            reading.tx += stats.udp_tx.bytes;
            reading.rx += stats.udp_rx.bytes;
            reading.relay_paths.push(key);
        }
        if let Some(ledger) = ledger {
            if ledger.lagged() {
                return None;
            }
            let (closed_tx, closed_rx, closed_keys) = ledger.closed_totals();
            reading.tx += closed_tx;
            reading.rx += closed_rx;
            for key in closed_keys {
                seen_any = true;
                if !reading.relay_paths.contains(&key) {
                    reading.relay_paths.push(key);
                }
            }
        }
        seen_any.then_some(reading)
    }
}

/// 一次尝试的 relay 括号, 沿途不断并入**见过的所有** relay path (§4.2)。
///
/// 为什么不是"`before` 的集合 ⊆ `after` 的集合"就够: 只有直连 path 时 `before` 的集合是**空的**,
/// 空集合的 `all()` 真空成立 —— 于是一次尝试在边界上短暂 fallback 到 relay、走掉一段字节、终态前
/// 又只剩直连, 会被读成"四个计数都是 0"并判 `relay_bytes_zero`。所以对账用的集合必须是**并集**:
/// open 前的读数、每个 chunk 边界的门禁采样、终态前的读数, 见过的 relay path 一个都不许漏。
pub(crate) struct RelayBracket {
    before: Option<RelayReading>,
    seen: std::collections::BTreeSet<String>,
}

impl RelayBracket {
    /// open 执行前的基线。`None` = 那一刻读不到 (不是 0)。
    pub(crate) fn new(before: Option<RelayReading>) -> Self {
        let mut seen = std::collections::BTreeSet::new();
        if let Some(before) = before.as_ref() {
            seen.extend(before.relay_paths.iter().cloned());
        }
        Self { before, seen }
    }

    /// 并入一次边界采样的 relay 读数。
    pub(crate) fn observe(&mut self, reading: Option<&RelayReading>) {
        if let Some(reading) = reading {
            self.seen.extend(reading.relay_paths.iter().cloned());
        }
    }

    /// 终态: `after` 与"本次见过的并集"对账, 得到四个计数。
    ///
    /// 并集分布在 `after` 里找不到 → 那条 relay path 中途关了, 它的字节已不在快照里, 相减会
    /// 得到一个假的零, 整份作废。两端任一读不到同样作废。**空的并集不是豁免**: 它只说明这一版
    /// 确实没观测到 relay path, 两个计数仍必须都在。
    pub(crate) fn close(&self, after: Option<&RelayReading>) -> RelayCounts {
        let (Some(before), Some(after)) = (self.before.as_ref(), after) else {
            return RelayCounts::unavailable();
        };
        if self
            .seen
            .iter()
            .any(|path| !after.relay_paths.contains(path))
        {
            return RelayCounts::unavailable();
        }
        RelayCounts {
            tx_before: Some(before.tx),
            tx_after: Some(after.tx),
            rx_before: Some(before.rx),
            rx_after: Some(after.rx),
        }
    }
}

/// 括号两端换算出的四个计数: `None` = 未采样 / 不可比, 不是 0。
pub(crate) struct RelayCounts {
    pub(crate) tx_before: Option<u64>,
    pub(crate) tx_after: Option<u64>,
    pub(crate) rx_before: Option<u64>,
    pub(crate) rx_after: Option<u64>,
}

impl RelayCounts {
    fn unavailable() -> Self {
        Self {
            tx_before: None,
            tx_after: None,
            rx_before: None,
            rx_after: None,
        }
    }
}

/// 本端一条已建连接上的一次路径观测。
///
/// 采样面在传输上 (要 `Connection`), 判定与记账在驱动上: daemon 在自己的进程里判, 客户端的
/// iroh 准入 lane 把观测量交给 `transfer_cli` 的门禁 —— 两边读的是同一批字段。
#[derive(Debug, Clone)]
pub(crate) struct PathObservation {
    pub(crate) class: PathClass,
    /// 只回答"当时直连到哪个地址", 不参与判定。
    pub(crate) direct_addr: Option<String>,
    /// 本端 relay 累计读数; `None` = 读不到 (不是 0)。
    pub(crate) relay: Option<RelayReading>,
}

impl PathObservation {
    /// 读不出路径类别: 判定按 `unknown` fail-closed (§3.1)。
    pub(crate) fn unknown() -> Self {
        Self {
            class: PathClass::Unknown,
            direct_addr: None,
            relay: None,
        }
    }
}

impl PathSampler<'_> {
    fn sample(&self) -> PathClass {
        self.sample_with_attempts(PATH_SAMPLE_ATTEMPTS)
    }

    fn sample_with_attempts(&self, attempts: usize) -> PathClass {
        match self {
            Self::Lane {
                conn,
                routable,
                ledger,
            } => {
                // 采样点之间发生过的迁移, 快照看不见 —— 台账看见了就不能再报 `direct` (§3.5)。
                // 这一条让"排队/重传的字节悄悄改走 relay、报告仍写 direct"不再成立: 下一次边界
                // 采样会读到 `relay`, 门禁按 `iroh_direct_path_lost` 拒。
                if ledger.is_some_and(|ledger| ledger.migrated_to_relay()) {
                    return PathClass::Relay;
                }
                for attempt in 0..attempts {
                    if let Ok(observed) = route(conn, *routable) {
                        match observed {
                            Route::Direct => return PathClass::Direct,
                            Route::Relay => return PathClass::Relay,
                            // `route` 从不返回 auto; 若哪天返回, 按读不出处理。
                            Route::Auto => break,
                        }
                    }
                    if attempt + 1 < attempts {
                        std::thread::sleep(PATH_SAMPLE_STEP);
                    }
                }
                PathClass::Unknown
            }
            // 按顺序取读数; 用完最后一个就一直用它 (单读数的用例写一个元素即可)。
            #[cfg(test)]
            Self::Script { readings, .. } => {
                let mut readings = readings.lock().expect("path readings poisoned");
                if readings.len() > 1 {
                    readings.remove(0)
                } else {
                    readings[0]
                }
            }
        }
    }

    /// 这条连接上数据路径是否曾被切到 relay (台账的 sticky 判定, §3.5)。
    ///
    /// `None` 台账 (无事件订阅 / 测试替身) 一律 `false`: 拿不到迁移证据时不额外收紧结论, 由
    /// `bulk_path_pin=false` 那一格如实声明"边界之间看不见"。
    fn migrated_to_relay(&self) -> bool {
        match self {
            Self::Lane { ledger, .. } => ledger.is_some_and(|ledger| ledger.migrated_to_relay()),
            #[cfg(test)]
            Self::Script { migrated, .. } => *migrated.lock().expect("migration flag poisoned"),
        }
    }

    /// 本端 relay 累计字节的**一次**读数 (§4.2 的括号端点)。
    ///
    /// `None` 是"读不到", 不是 0: 生产侧在读不到或在场集合对不上时给 `None` (见 `RelayReading`),
    /// 测试侧靠 `Script` 显式钉 `None`。四个计数最终是 `Option<u64>`, 所以这条区分能一路带到
    /// 快照与 JSON —— 中间任何一层把它当 0 处理, `relay_bytes_zero` 就会在"没接仪表"时成立。
    fn relay_read(&self) -> Option<RelayReading> {
        match self {
            Self::Lane { conn, ledger, .. } => RelayReading::read(&conn.paths(), *ledger),
            #[cfg(test)]
            Self::Script { relay, .. } => {
                let mut readings = relay.lock().expect("relay readings poisoned");
                if readings.is_empty() {
                    return None;
                }
                if readings.len() > 1 {
                    readings.remove(0)
                } else {
                    readings[0].clone()
                }
            }
        }
    }

    /// 此刻被选中的那条 path 的对端地址 —— 只在它是直连 (IP) 时给出。
    ///
    /// 证据里的 `direct_addr` 只回答"当时直连到哪个地址", 不参与任何判定; 读不到就是 `None`,
    /// 不影响 `path_class` (那一格由门禁的采样决定)。
    fn selected_direct_addr(&self) -> Option<String> {
        match self {
            Self::Lane { conn, .. } => conn
                .paths()
                .iter()
                .find(|path| path.is_selected())
                .map(|path| path.remote_addr().clone())
                .filter(|address| matches!(address, TransportAddr::Ip(_)))
                .map(|address| address.to_string()),
            #[cfg(test)]
            Self::Script { .. } => None,
        }
    }
}

#[cfg(test)]
impl PathSampler<'static> {
    /// 同时钉住路径读数与 relay 读数: 括号的两端各取走一个 `relay` 元素。
    fn script_with_relay(readings: Vec<PathClass>, relay: Vec<Option<RelayReading>>) -> Self {
        Self::Script {
            readings: Mutex::new(readings),
            relay: Mutex::new(relay),
            migrated: Mutex::new(false),
        }
    }

    /// 钉住"边界之间发生过一次迁到 relay 的选路"。
    fn migrated(mut self) -> Self {
        if let Self::Script { migrated, .. } = &mut self {
            *migrated.lock().expect("migration flag poisoned") = true;
        }
        self
    }
}

#[cfg(test)]
impl RelayReading {
    /// 一次 relay 累计读数 (不含具体 relay path 地址): 括号相减的用例只需要这两个数。
    fn at(tx: u64, rx: u64) -> Self {
        Self {
            tx,
            rx,
            relay_paths: Vec::new(),
        }
    }
}

/// 这条请求是本次尝试的开头, 还是它的后续一步。
#[derive(Clone, Copy, PartialEq, Eq)]
enum BulkStep {
    Open,
    Continue,
}

/// bulk 的逐 chunk 检查门禁 (§3.1): open 与每个 chunk 边界各采样、各判一次。
///
/// `attempts` 记的是**每条在途传输是否曾观测到 direct**, 不是"当前是否 direct" ——
/// 只有前者能把"中途掉 relay" (`iroh_direct_path_lost`) 与"从来没有直连"
/// (`iroh_direct_path_unavailable`) 分成两个码。按键而不是单槽, 是因为同一条连接上
/// 可以交错两条传输 (A 的 chunk、B 的 chunk), 单槽会让 B 的 open 把 A 的"曾直连"清掉。
///
/// **这层不做传输层 pin** (`bulk_path_pin = false`): 边界之间的排队与重传它看不到,
/// 也禁不了 QUIC 的路径迁移 (§3.5)。
struct BulkPathGate {
    capability: PathCapability,
    attempts: HashMap<String, bool>,
}

impl BulkPathGate {
    fn new(capability: PathCapability) -> Self {
        Self {
            capability,
            attempts: HashMap::new(),
        }
    }

    /// 一次采样 → 一次判定。
    ///
    /// open **无条件**把这条传输复位: 同 id 的幂等重试是**新的一次尝试**, 继承上一次的
    /// "曾直连"会把 `unavailable` 误判成 `lost`。判定为拒时把条目移掉 —— 一次失败的尝试
    /// 不该留下可供下一次继承的状态。
    #[cfg(test)]
    fn admit(
        &mut self,
        step: BulkStep,
        attempt: Option<&str>,
        observed: PathClass,
    ) -> BulkDecision {
        self.admit_with_policy(step, attempt, observed, UploadPolicy::DirectOnly)
    }

    fn admit_with_policy(
        &mut self,
        step: BulkStep,
        attempt: Option<&str>,
        observed: PathClass,
        policy: UploadPolicy,
    ) -> BulkDecision {
        let mut seen = match (step, attempt) {
            (BulkStep::Open, Some(id)) => {
                self.attempts.insert(id.to_owned(), false);
                false
            }
            (_, Some(id)) => *self.attempts.entry(id.to_owned()).or_insert(false),
            // 没有 transfer_id 就分不清是哪一次尝试: 按"未观测到直连"判 (fail-closed),
            // 执行器随后按它自己的规则拒这条载荷。
            (_, None) => false,
        };
        if observed == PathClass::Direct {
            seen = true;
        }
        if let Some(id) = attempt {
            self.attempts.insert(id.to_owned(), seen);
        }
        let decision = crate::bulk_path::decide_upload(self.capability, observed, seen, policy);
        if decision != BulkDecision::Allowed {
            if let Some(id) = attempt {
                self.attempts.remove(id);
            }
        }
        decision
    }
}

/// 一条 bulk 请求过不过路径门禁; `Some(code)` = 拒, 码取自判定表。
///
/// `@file-list` / `@file-cancel` 不搬字节, 因此不过路径门禁: 拒一条 cancel 只会
/// 把半成品留在盘上, 换不来任何"字节没走 relay"的保证。
///
/// 注意门禁的粒度: 上传方向的 chunk 载荷内联在请求行里, daemon 读到 `transfer_id` 之前
/// 那一 chunk 的字节**已经过线** (at most one chunk in flight)。"上传方向线上一字节为零"
/// 只能由发送端的 pre-send 门禁保证, 不在这一层。
fn gate_bulk(
    gate: &mut BulkPathGate,
    sampler: &PathSampler,
    verb: Option<&crate::control_core::FileTransferVerb<'_>>,
    transfer_id: Option<&str>,
    upload: Option<&UploadAdmission>,
) -> GateVerdict {
    use crate::control_core::FileTransferVerb;

    let step = match verb {
        Some(FileTransferVerb::PutFile(_) | FileTransferVerb::GetFile(_)) => BulkStep::Open,
        Some(FileTransferVerb::Chunk(_) | FileTransferVerb::End(_) | FileTransferVerb::Read(_)) => {
            BulkStep::Continue
        }
        _ => return GateVerdict::Ungated,
    };
    let policy = match upload {
        Some(upload) if upload.allows(verb, transfer_id) => upload.policy,
        _ => UploadPolicy::DirectOnly,
    };
    let observed = if policy == UploadPolicy::Auto {
        sampler.sample_with_attempts(1)
    } else {
        sampler.sample()
    };
    let decision = gate.admit_with_policy(step, transfer_id, observed, policy);
    GateVerdict::Gated {
        observed,
        refusal: match decision {
            BulkDecision::Allowed => None,
            BulkDecision::Refused(code) => Some(code),
        },
    }
}

/// 门禁对这条请求的结论, 连同它读到的那次采样。
///
/// 采样要**一次**、两处用: 门禁拿它判, 证据 (daemon 半快照) 拿它记 `path_class`。各读一次
/// 会留下"拒了但同时记成 direct"这种自相矛盾的可能。
enum GateVerdict {
    Gated {
        observed: PathClass,
        refusal: Option<&'static str>,
    },
    /// 不搬字节 / 不是 bulk 动词: 既不过门禁, 也不进证据。
    Ungated,
}

/// 载荷里的 `transfer_id` —— 一次尝试的身份。
///
/// 载荷本身不合法时读不到, 于是 attempt 为 `None`: 门禁照做, 执行器随后按它自己的规则
/// 拒这条请求。这里不替执行器判载荷合法性。
fn payload_transfer_id(payload: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()?
        .get("transfer_id")?
        .as_str()
        .map(str::to_owned)
}

/// daemon 一侧一次 bulk 尝试的括号采样与字节记账 (§4.2/§4.3)。
///
/// 括号的两端是这条连接上的 relay 累计量: open **执行前**取 `before`, 终态请求**执行后**取
/// `after`。中间每一步只累加"被 daemon 确认过"的字节 —— 记账在发送之前会把从未落盘的字节
/// 算进去, 两端 join 就对不上账 (§4.3)。
struct AttemptEvidence {
    _serving: Option<roaming::LanePermit>,
    /// 两端快照对齐用的身份 (§4.3): 客户端在 open 载荷里交来的那个, 缺省时由 daemon 派生。
    attempt_id: String,
    direction: &'static str,
    bracket: RelayBracket,
    /// 每次边界采样后的类别, **最后一次赢了**: 门禁只在全 direct 时放行, 所以能走到终态的
    /// 尝试这一格就是 `direct`; 中途掉 relay 的那次会被拒, 快照按 `aborted` 记。
    path_class: PathClass,
    direct_addr: Option<String>,
    bulk_bytes: u64,
    wire_bytes: u64,
    chunks: u64,
}

/// 本端 (daemon) 的 bulk 证据表, 键是 `transfer_id`。
///
/// 与 `BulkPathGate` 分开: 门禁的问题是"这条请求能不能过", 证据的问题是"这次尝试搬了多少字节、
/// 两端对不对得上"。合成一个结构会让"拒了"同时意味着"证据没了" —— 而拒绝本身正是最该留证据的时刻。
struct DaemonPathEvidence {
    capability: PathCapability,
    attempts: HashMap<String, AttemptEvidence>,
    /// 每个 `transfer_id` 被 open 过几次 —— 只用来派生缺省的 `attempt_id` (§2.2)。
    opens: HashMap<String, u64>,
    protection: Option<roaming::LaneProtection>,
}

impl DaemonPathEvidence {
    fn new(capability: PathCapability) -> Self {
        Self {
            capability,
            attempts: HashMap::new(),
            opens: HashMap::new(),
            protection: None,
        }
    }

    fn track(&self, bulk: bool) -> io::Result<Option<roaming::LanePermit>> {
        self.protection
            .as_ref()
            .map(|lane| lane.enter(bulk))
            .transpose()
    }

    /// open 执行**前**的基线。同 id 重开是一次新尝试, 旧基线必须被覆盖 (§4.2)。
    fn begin(
        &mut self,
        transfer_id: &str,
        attempt_id: Option<&str>,
        direction: &'static str,
        sampler: &PathSampler,
    ) {
        let seq = self.opens.entry(transfer_id.to_owned()).or_insert(0);
        *seq += 1;
        let attempt_id = attempt_id
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{transfer_id}#{seq}"));
        self.attempts.insert(
            transfer_id.to_owned(),
            AttemptEvidence {
                _serving: None,
                attempt_id,
                direction,
                bracket: RelayBracket::new(sampler.relay_read()),
                path_class: PathClass::Unknown,
                direct_addr: None,
                bulk_bytes: 0,
                wire_bytes: 0,
                chunks: 0,
            },
        );
    }

    /// 记下这一次边界的采样结果。
    fn observe(&mut self, transfer_id: &str, observed: PathClass, sampler: &PathSampler) {
        let Some(attempt) = self.attempts.get_mut(transfer_id) else {
            return;
        };
        attempt.path_class = observed;
        if observed == PathClass::Direct && attempt.direct_addr.is_none() {
            attempt.direct_addr = sampler.selected_direct_addr();
        }
        // 边界上的 relay 读数也并入括号的并集: 中途短暂 fallback 走过的 relay 字节必须在终态时
        // 能被"这条 path 现在不见了"这条规则挡住 (§4.2)。
        let relay = sampler.relay_read();
        attempt.bracket.observe(relay.as_ref());
    }

    /// 记一块**已被 daemon 确认**的字节。
    ///
    /// 零字节块不计数: 一次空文件传输的 `chunks > 0` 会让 §4.3 的第 2 条 (本次确有字节移动)
    /// 在没搬任何字节时成立 —— 那正是它要挡的空真。
    fn note_confirmed(&mut self, transfer_id: &str, bulk: u64, wire: u64) {
        if bulk == 0 && wire == 0 {
            return;
        }
        if let Some(attempt) = self.attempts.get_mut(transfer_id) {
            attempt.bulk_bytes += bulk;
            attempt.wire_bytes += wire;
            attempt.chunks += 1;
        }
    }

    /// 终态: 取 `after`、给这份尝试收尾, 返回要挂进响应信的 `evidence` 子对象。
    ///
    /// `aborted` 只由"这条尝试没有成功走完"决定, 不由调用方感觉决定。
    fn finalize(
        &mut self,
        transfer_id: &str,
        sampler: &PathSampler,
        aborted: bool,
    ) -> Option<serde_json::Value> {
        let mut attempt = self.attempts.remove(transfer_id)?;
        // 采样点之间发生过迁移: 这次尝试的路径类别**不许**再写 `direct`。字节可能已经走过 relay,
        // 而这一步之前的所有边界读数都是直连 —— 保留 `direct` 正是"静默改路后仍报 direct"。
        if sampler.migrated_to_relay() {
            attempt.path_class = PathClass::Relay;
        }
        let after = sampler.relay_read();
        // 对账用的是"本次见过的 relay path 并集"而不是 `before` 那一刻的集合 (见 `RelayBracket`)。
        let bracket = attempt.bracket.close(after.as_ref());
        let snapshot = crate::bulk_path::BulkPathSnapshot {
            attempt_id: attempt.attempt_id,
            transfer_id: transfer_id.to_owned(),
            direction: attempt.direction.to_owned(),
            capability: self.capability,
            path_class: attempt.path_class,
            direct_addr: attempt.direct_addr,
            bulk_bytes: attempt.bulk_bytes,
            wire_bytes: attempt.wire_bytes,
            chunks: attempt.chunks,
            // daemon 也不检测同连接上的并发流量: `null`, 不是 `false` (§4.3)。
            concurrency_suspected: None,
            endpoint: "daemon".to_owned(),
            build: crate::build_info::BUILD_SHA.to_owned(),
            relay_tx_before: bracket.tx_before,
            relay_tx_after: bracket.tx_after,
            relay_rx_before: bracket.rx_before,
            relay_rx_after: bracket.rx_after,
            aborted,
        };
        Some(snapshot.to_json())
    }
}

/// 载荷里客户端交来的 `attempt_id` (§2.2 的可选字段)。
///
/// 不合法 / 缺省都给 `None`: daemon 随后按 `transfer_id#序号` 派生一个。这里不替执行器判载荷。
fn payload_attempt_id(payload: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()?
        .get("attempt_id")?
        .as_str()
        .map(str::to_owned)
}

/// base64 串解码后的字节数 —— 不真解码, 只按长度与填充算。
///
/// `bulk_bytes` 记的是载荷字节, `wire_bytes` 记的是压上控制行的 base64 字节 (§4.3), 两者都要。
fn decoded_base64_len(encoded: &str) -> u64 {
    let padding = encoded
        .as_bytes()
        .iter()
        .rev()
        .take_while(|byte| **byte == b'=')
        .count() as u64;
    (encoded.len() as u64 / 4)
        .saturating_mul(3)
        .saturating_sub(padding)
}

/// 响应里的载荷对象: 带 id 的信封取 `value`, 错误信与裸对象取它自己。
fn response_payload(
    outcome: &crate::control_frames::ControlExecutionOutcome,
) -> Option<serde_json::Value> {
    use crate::control_frames::ControlFrame;

    let [ControlFrame::ResponseLine(line)] = outcome.outbound_frames.as_slice() else {
        return None;
    };
    let value: serde_json::Value = serde_json::from_str(line.strip_prefix("@response ")?).ok()?;
    match value.get("value") {
        Some(inner @ serde_json::Value::Object(_)) => Some(inner.clone()),
        _ => match value {
            serde_json::Value::Object(_) => Some(value),
            _ => None,
        },
    }
}

/// 逻辑传输的 owner 身份: 同一条 iroh 准入 lane 默认就是 lane 自己的 owner;
/// 若请求在顶部字段里带来了 `owner_token` (CLI 每次调用一个稳定的 token), 把它
/// 绑在对端 endpoint id 后面 —— 同一对端同一 token 的新 lane (重拨 / 切 relay)
/// 仍是同一逻辑传输的所有者, 另一作业或另一对端即使拿到 id 也过不了 owner 校验。
/// token 由持有签名的准入对端自己生成, 只用于区分该对端名下的不同作业, 不替代准入。
fn logical_transfer_owner(owner: &TransferOwner, command: &ControlCommand) -> TransferOwner {
    let token = crate::control_core::file_transfer_verb(command)
        .as_ref()
        .and_then(verb_payload)
        .and_then(|payload| {
            serde_json::from_str::<serde_json::Value>(payload)
                .ok()?
                .get("owner_token")?
                .as_str()
                .map(str::to_owned)
        });
    match token.filter(|token| !token.is_empty() && token.len() <= 128) {
        Some(token) => owner.with_token(&token),
        None => owner.clone(),
    }
}

/// 一条 bulk 请求的完整处理: 门禁 → 执行 → 记账 → 终态时把 daemon 半快照挂进响应。
///
/// 半快照**不新开传输**: 它落在已有的终态响应信封里 (§4.3)。上传的终态是 `@file-end`
/// (成功或失败), 下载的终态是 `eof:true` 的那一帧 `@file-read`, 中止的终态是 `@file-cancel`
/// 与门禁拒绝。
fn serve_bulk_request(
    transport: &mut ControlTransport,
    request_id: Option<u64>,
    command: &ControlCommand,
    sampler: &PathSampler,
    gate: &mut BulkPathGate,
    evidence: &mut DaemonPathEvidence,
    upload: Option<&mut UploadAdmission>,
    owner: &TransferOwner,
    holder: &TransferOwner,
) -> io::Result<()> {
    use crate::control_core::FileTransferVerb;

    let started = std::time::Instant::now();
    let verb = crate::control_core::file_transfer_verb(command);
    let transfer_id = verb
        .as_ref()
        .and_then(verb_payload)
        .and_then(payload_transfer_id);
    let mut serving = if transfer_id.is_some() {
        evidence.track(true)?
    } else {
        None
    };

    // 基线必须先于执行器: open 一旦建会话/碰盘, 这次尝试就已经开始了 (§4.2)。
    if let (Some(verb), Some(id)) = (verb.as_ref(), transfer_id.as_deref()) {
        match verb {
            FileTransferVerb::PutFile(payload) => {
                evidence.begin(id, payload_attempt_id(payload).as_deref(), "put", sampler);
            }
            FileTransferVerb::GetFile(payload) => {
                evidence.begin(id, payload_attempt_id(payload).as_deref(), "get", sampler);
            }
            _ => {}
        }
    }

    match gate_bulk(
        gate,
        sampler,
        verb.as_ref(),
        transfer_id.as_deref(),
        upload.as_deref(),
    ) {
        GateVerdict::Gated {
            observed,
            refusal: None,
        } => {
            if let Some(id) = transfer_id.as_deref() {
                evidence.observe(id, observed, sampler);
            }
        }
        GateVerdict::Gated {
            observed,
            refusal: Some(code),
        } => {
            log::info!("iroh bulk refused code={code}");
            let mut outcome = crate::control_frames::ControlExecutionOutcome::from_response_line(
                crate::control_core::render_protocol_error_response(
                    request_id,
                    LANE_REFUSED_CODE,
                    code,
                ),
            );
            if let Some(id) = transfer_id.as_deref() {
                evidence.observe(id, observed, sampler);
                // 被拒的尝试同样要留证据: 这次没搬字节, 但"那一刻读到的是 relay / 读不出"
                // 正是结论本身。按 `aborted` 记 —— 它不是结论 (§4.3)。
                if let Some(evidence_json) = evidence.finalize(id, sampler, true) {
                    outcome = splice_evidence(outcome, evidence_json);
                }
            }
            ControlPeerSession::new("iroh-admitted").dispatch_outcome(outcome, transport)?;
            return Ok(());
        }
        GateVerdict::Ungated => {}
    }

    let logical_owner = logical_transfer_owner(owner, command);
    let Some(outcome) = crate::control_core::execute_file_transfer_request(
        request_id,
        command,
        Some(&logical_owner),
        Some(holder),
    ) else {
        return refuse_frame(transport, request_id, LANE_REFUSED_CODE, LANE_REFUSED);
    };

    let payload = response_payload(&outcome);
    let failed = payload
        .as_ref()
        .map(|value| value.get("error").is_some() || value.get("code").is_some())
        .unwrap_or(true);
    if !failed
        && matches!(
            verb,
            Some(FileTransferVerb::PutFile(_) | FileTransferVerb::GetFile(_))
        )
    {
        if let Some(attempt) = transfer_id
            .as_deref()
            .and_then(|id| evidence.attempts.get_mut(id))
        {
            attempt._serving = serving.take();
        }
    }

    if let Some(upload) =
        upload.filter(|upload| Some(upload.transfer_id.as_str()) == transfer_id.as_deref())
    {
        match verb {
            Some(FileTransferVerb::PutFile(_)) => upload.opened = !failed,
            Some(FileTransferVerb::End(_) | FileTransferVerb::Cancel(_)) => upload.opened = false,
            _ => {}
        }
    }

    let mut terminal: Option<serde_json::Value> = None;
    if let (Some(verb), Some(id)) = (verb.as_ref(), transfer_id.as_deref()) {
        match verb {
            // 上传: 一块被 daemon 确认后才入账 —— 记账在发送之前会把从未落盘的字节算进去。
            FileTransferVerb::Chunk(payload) => {
                if !failed {
                    let data = serde_json::from_str::<serde_json::Value>(payload)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("data")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        });
                    if let Some(data) = data {
                        evidence.note_confirmed(id, decoded_base64_len(&data), data.len() as u64);
                    }
                }
            }
            // 下载: 字节由 daemon 发出, 应答里带的就是它这次真送出去的量。
            FileTransferVerb::Read(_) => {
                if !failed {
                    let length = payload
                        .as_ref()
                        .and_then(|value| value.get("length"))
                        .and_then(serde_json::Value::as_u64);
                    let data = payload
                        .as_ref()
                        .and_then(|value| value.get("data"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    if let (Some(length), Some(data)) = (length, data) {
                        evidence.note_confirmed(id, length, data.len() as u64);
                    }
                    let eof = payload
                        .as_ref()
                        .and_then(|value| value.get("eof"))
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if eof {
                        terminal = evidence.finalize(id, sampler, false);
                    }
                }
            }
            FileTransferVerb::End(_) => {
                terminal = evidence.finalize(id, sampler, failed);
            }
            FileTransferVerb::Cancel(_) => {
                terminal = evidence.finalize(id, sampler, true);
            }
            _ => {}
        }
    }

    let outcome = match terminal {
        Some(evidence_json) => splice_evidence(outcome, evidence_json),
        None => outcome,
    };
    ControlPeerSession::new("iroh-admitted").dispatch_outcome(outcome, transport)?;
    // 这条只证明**本机**把应答写进了流 (dispatch → `write_all` 返回成功), 不证明对端收到 ——
    // 反过来, 没有它时也分不出"未处理"与"写失败"。它把判别变三态: 有 ⇒ 本机写成功; 只有入站的
    // `verb=…` 行 ⇒ 请求到了、应答没写成功; 两者都没有 ⇒ 这次请求没被这张 lane 观测到。
    log::debug!(
        "iroh bulk ack verb={} transfer_id={} failed={} elapsed_ms={}",
        match verb.as_ref() {
            Some(FileTransferVerb::PutFile(_)) => "@put-file",
            Some(FileTransferVerb::GetFile(_)) => "@get-file",
            Some(FileTransferVerb::Chunk(_)) => "@file-chunk",
            Some(FileTransferVerb::End(_)) => "@file-end",
            Some(FileTransferVerb::Read(_)) => "@file-read",
            Some(FileTransferVerb::Cancel(_)) => "@file-cancel",
            Some(FileTransferVerb::List) | None => "@file-list",
        },
        transfer_id.as_deref().unwrap_or("-"),
        failed,
        started.elapsed().as_millis()
    );
    Ok(())
}

/// 动词的请求载荷 (不含 `@file-list`, 它没有载荷)。
fn verb_payload<'a>(verb: &crate::control_core::FileTransferVerb<'a>) -> Option<&'a str> {
    use crate::control_core::FileTransferVerb;

    match verb {
        FileTransferVerb::PutFile(payload)
        | FileTransferVerb::GetFile(payload)
        | FileTransferVerb::Chunk(payload)
        | FileTransferVerb::End(payload)
        | FileTransferVerb::Read(payload)
        | FileTransferVerb::Cancel(payload) => Some(payload),
        FileTransferVerb::List => None,
    }
}

/// 把 `evidence` 挂进这个 outcome 唯一那条 `@response` 的对象里。
///
/// 不改传输、不改协议: daemon 半快照就落在已有的终态响应信封里 (§4.3)。解析不出对象时原样返回 ——
/// 证据是旁路产物, 不该让一条已经成立的响应因为"我加不上字段"而变成失败; 但也不假装挂上了。
fn splice_evidence(
    outcome: crate::control_frames::ControlExecutionOutcome,
    evidence: serde_json::Value,
) -> crate::control_frames::ControlExecutionOutcome {
    use crate::control_frames::{ControlExecutionOutcome, ControlFrame};

    let [ControlFrame::ResponseLine(line)] = outcome.outbound_frames.as_slice() else {
        return outcome;
    };
    let Some(body) = line.strip_prefix("@response ") else {
        return outcome;
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(body) else {
        return outcome;
    };
    // 带 id 的响应是 `{"id":N,"value":{...}}`: 载荷在 `value` 里。错误信是裸对象, 载荷就是它自己。
    let target = match value.get_mut("value") {
        Some(serde_json::Value::Object(payload)) => payload,
        Some(_) => return outcome,
        None => match &mut value {
            serde_json::Value::Object(payload) => payload,
            _ => return outcome,
        },
    };
    target.insert("evidence".to_owned(), evidence);
    ControlExecutionOutcome::from_response_line(format!("@response {value}"))
}

fn certificates(path: &Path) -> io::Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    rustls_pemfile::certs(&mut BufReader::new(File::open(path)?)).collect()
}

fn runtime() -> io::Result<Runtime> {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

async fn endpoint(
    key: SecretKey,
    bind: Option<SocketAddr>,
    alpn: &[u8],
    relay: Option<&Relay>,
) -> Result<Endpoint> {
    endpoint_with_network(key, bind, alpn, relay, false).await
}

async fn endpoint_with_network(
    key: SecretKey,
    bind: Option<SocketAddr>,
    alpn: &[u8],
    relay: Option<&Relay>,
    routable: bool,
) -> Result<Endpoint> {
    let transport = match relay {
        Some(relay) => Some(lane_relay(relay, routable)?),
        None => None,
    };
    endpoint_on(key, bind, &[alpn], transport, routable).await
}

/// The lane's own relay, which this process hosts or dials as a full relay: it
/// carries data, so it keeps QUIC address discovery on.
fn lane_relay(relay: &Relay, routable: bool) -> Result<RelayTransport> {
    relay_allowed(&relay.url, relay.qad_port, routable)?;
    Ok((
        RelayRoots::Lane(relay.root_cert.clone()).config()?,
        RelayMode::Custom(RelayMap::from_iter([RelayConfig::new(
            relay.url.clone(),
            Some(RelayQuicConfig::new(relay.qad_port)),
        )])),
    ))
}

fn directory_url_ok(url: &RelayUrl, routable: bool) -> Result<()> {
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err("iroh directory relay requires an explicit HTTPS relay".into());
    }
    if !routable && url.host_str() != Some("127.0.0.1") {
        return Err("P1 iroh requires an explicit HTTPS loopback relay".into());
    }
    Ok(())
}

/// A directory relay is only dialled, so it needs no QAD hop: turning discovery
/// off keeps the directory request on the relay instead of letting it drift onto
/// a direct path, which is the path a NAT'd directory does not have.
fn directory_relay(relay: &DirectoryRelay, routable: bool) -> Result<RelayTransport> {
    directory_url_ok(&relay.url, routable)?;
    Ok((
        relay_roots(None, relay).config()?,
        RelayMode::Custom(RelayMap::from_iter([RelayConfig::new(
            relay.url.clone(),
            None,
        )])),
    ))
}

/// Which roots verify one endpoint's relays. A directory relay is trusted only
/// once the operator names its CA chain, and that named anchor is what allows an
/// endpoint shared with the lane to keep accepting public WebPKI roots beside the
/// lane's pinned chain — a public hop cannot be verified by a private anchor.
/// Widening therefore hangs on the explicit `directory.relay.root_cert`, never on
/// `via_relay` alone.
#[derive(Debug, PartialEq, Eq)]
enum RelayRoots {
    /// The lane's own chain, and nothing else.
    Lane(PathBuf),
    /// Only this chain, for a directory endpoint that dials one relay and nothing
    /// else.
    Pinned(PathBuf),
    /// The lane's pinned chain plus the directory relay's named chain. Still
    /// pinned: no endpoint ever falls back to public WebPKI, so a public
    /// directory relay needs the operator to hand in that root bundle as
    /// `root_cert` instead of trusting every public CA.
    LaneAndDirectory(PathBuf, PathBuf),
}

/// The one place that decides what an endpoint trusts: a directory-only endpoint
/// pins the chain the profile named, while an endpoint that also carries the lane
/// pins the two chains together. Neither ever falls back to public WebPKI.
fn relay_roots(lane: Option<&Relay>, directory: &DirectoryRelay) -> RelayRoots {
    match lane {
        Some(lane) => {
            RelayRoots::LaneAndDirectory(lane.root_cert.clone(), directory.root_cert.clone())
        }
        None => RelayRoots::Pinned(directory.root_cert.clone()),
    }
}

impl RelayRoots {
    fn config(&self) -> io::Result<CaTlsConfig> {
        Ok(match self {
            Self::Lane(chain) | Self::Pinned(chain) => {
                CaTlsConfig::custom_roots(certificates(chain)?)
            }
            Self::LaneAndDirectory(lane, directory) => {
                CaTlsConfig::custom_roots(certificates(lane)?)
                    .with_extra_roots(certificates(directory)?)
            }
        })
    }
}

/// A directory and the lane live on one endpoint once the directory is relay
/// carried: a peer identity holds one connection per relay, so a second endpoint
/// of the same peer on the same relay would evict the first one every few
/// seconds. That endpoint keeps both relays in one map and one root set.
fn shared_relay(
    lane: &Relay,
    directory: &DirectoryRelay,
    routable: bool,
) -> Result<RelayTransport> {
    relay_allowed(&lane.url, lane.qad_port, routable)?;
    directory_url_ok(&directory.url, routable)?;
    let mut map = RelayMap::from_iter([RelayConfig::new(
        lane.url.clone(),
        Some(RelayQuicConfig::new(lane.qad_port)),
    )]);
    if directory.url != lane.url {
        map.insert(
            directory.url.clone(),
            Arc::new(RelayConfig::new(directory.url.clone(), None)),
        );
    }
    Ok((
        relay_roots(Some(lane), directory).config()?,
        RelayMode::Custom(map),
    ))
}

async fn endpoint_on(
    key: SecretKey,
    bind: Option<SocketAddr>,
    alpns: &[&[u8]],
    transport: Option<RelayTransport>,
    routable: bool,
) -> Result<Endpoint> {
    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(alpns.iter().map(|alpn| alpn.to_vec()).collect())
        .clear_ip_transports()
        .clear_address_lookup()
        .portmapper_config(PortmapperConfig::Disabled)
        .relay_mode(RelayMode::Disabled);
    if let Some(bind) = bind {
        builder = builder.bind_addr(bindable(bind, routable)?)?;
    }
    if let Some((roots, mode)) = transport {
        builder = builder.ca_tls_config(roots).relay_mode(mode);
    }
    Ok(builder.bind().await?)
}

async fn directory_endpoint(
    key: SecretKey,
    bind: Option<SocketAddr>,
    relay: Option<&DirectoryRelay>,
    routable: bool,
) -> Result<Endpoint> {
    let transport = match relay {
        Some(relay) => Some(directory_relay(relay, routable)?),
        None => None,
    };
    endpoint_on(key, bind, &[DIRECTORY_ALPN], transport, routable).await
}

async fn frame_get<T: DeserializeOwned>(read: &mut RecvStream, limit: usize) -> Result<T> {
    let bytes = timeout(IO, read.read_to_end(limit)).await??;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn frame_put<T: Serialize>(write: &mut SendStream, value: &T, limit: usize) -> Result<()> {
    let buf = serde_json::to_vec(value)?;
    if buf.len() > limit {
        return Err("iroh directory frame too large".into());
    }
    timeout(IO, write.write_all(&buf)).await??;
    write.finish()?;
    Ok(())
}

/// A renewal only has whatever lease time is left: an attempt that starts late must
/// not outlive the deadline it refreshes, or the daemon denies every peer for the
/// difference. A healthy renewal keeps the full directory budget.
fn renewal_budget(remaining: Duration) -> Duration {
    DIRECTORY_CONNECT.min(remaining)
}

async fn directory_call(
    ep: &Endpoint,
    dial: &DirectoryDial,
    request: DirectoryRequest,
    routable: bool,
    budget: Duration,
) -> Result<DirectoryReply> {
    let budget = budget.min(match dial.relay {
        Some(_) => DIRECTORY_CONNECT,
        None => CONNECT,
    });
    // One call touches several steps (connect, open, write, read), and a daemon
    // renews every `RENEW` against a `LEASE`: bounding the call as a whole is what
    // keeps it inside the lease, instead of adding up the steps and hoping each one
    // stops short of its own budget.
    let call = async {
        let conn = timeout(budget, ep.connect(dial.addr.clone(), DIRECTORY_ALPN)).await??;
        let (mut send, mut read) = timeout(IO, conn.open_bi()).await??;
        frame_put(&mut send, &request, MAX_DIRECTORY).await?;
        let reply = frame_get(&mut read, request.reply_limit()).await?;
        // The lane logs `iroh_path=` for its own dial; the directory hop reports
        // what carried it too — but only once the reply is in hand, because a path
        // printed ahead of the result would leave a `relay` reading behind for a
        // lookup that then failed.
        if dial.relay.is_some() {
            match route(&conn, routable) {
                Ok(actual) => log_directory_path(actual),
                Err(err) => log::debug!("iroh_directory_path=unknown ({err})"),
            }
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(reply)
    };
    match timeout(budget, call).await?? {
        DirectoryReply::Rejected { reason } => Err(DirectoryRejection(reason).into()),
        reply => Ok(reply),
    }
}

#[derive(Debug)]
struct DirectoryRejection(String);

impl std::fmt::Display for DirectoryRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DirectoryRejection {}

/// What carried the last successful directory hop. A `via_relay` daemon renews
/// every five seconds, so the path is logged at `info` only when it changes and at
/// `debug` otherwise: a steady daemon must not add a line per renewal.
static DIRECTORY_PATH: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn log_directory_path(actual: Route) {
    let seen = match actual {
        Route::Relay => 1,
        _ => 2,
    };
    let previous = DIRECTORY_PATH.swap(seen, Ordering::Relaxed);
    if previous == seen {
        log::debug!("iroh_directory_path={}", actual.label());
    } else {
        log::info!("iroh_directory_path={}", actual.label());
    }
}

struct Registry {
    owners: HashMap<String, EndpointId>,
    readers: Vec<EndpointId>,
    leases: HashMap<String, (EndpointAddr, Instant)>,
    /// The newest generation accepted per name. Monotonic: a write older than
    /// this is refused, never merged into the lease above.
    generations: HashMap<String, u64>,
    relay: RelayUrl,
    routable: bool,
}

impl Registry {
    fn request(&mut self, peer: EndpointId, request: DirectoryRequest) -> DirectoryReply {
        let reject = |reason: &str| DirectoryReply::Rejected {
            reason: reason.into(),
        };
        if matches!(
            request,
            DirectoryRequest::Lookup { .. } | DirectoryRequest::List
        ) && !self.readers.contains(&peer)
        {
            return reject("iroh_lookup_denied");
        }
        match request {
            DirectoryRequest::Register {
                name,
                addr,
                generation,
            } => {
                // One name, one owner, one relay; the IP candidates are whatever
                // interfaces the daemon currently has. A wildcard bind advertises
                // the enumerated addresses, never a literal unspecified one, and
                // the container is a set, so a repeat cannot survive either.
                let ip_candidates = addr.ip_addrs().count();
                if self.owners.get(&name) != Some(&peer)
                    || addr.id != peer
                    || ip_candidates == 0
                    || addr
                        .ip_addrs()
                        .any(|a| a.port() == 0 || candidate_ok(*a, self.routable).is_err())
                    || addr.relay_urls().count() != 1
                    || addr.relay_urls().next() != Some(&self.relay)
                {
                    // `iroh_registration_denied` covers five causes, so a pairing
                    // mistake across two profiles is unreadable without both sides.
                    log::info!(
                        "iroh registration denied name={name} expected_relay={} carried_relay={}",
                        self.relay,
                        addr.relay_urls()
                            .map(|url| url.to_string())
                            .collect::<Vec<_>>()
                            .join(",")
                    );
                    return reject("iroh_registration_denied");
                }
                if let Some(generation) = generation {
                    let newest = self.generations.entry(name.clone()).or_insert(generation);
                    if generation < *newest {
                        // A withdrawal already moved this name past that
                        // generation: accepting the write would re-publish a
                        // candidate the receiver has given up.
                        log::info!(
                            "iroh directory refused stale write name={name} generation={generation} newest={newest}"
                        );
                        return reject("iroh_registration_stale");
                    }
                    *newest = generation;
                }
                log::info!(
                    "iroh directory registered name={name} candidates={}",
                    addr.ip_addrs()
                        .map(|ip| ip.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                );
                self.leases.insert(name, (addr, Instant::now() + LEASE));
                DirectoryReply::Registered
            }
            DirectoryRequest::Lookup { name } => match self.leases.get(&name) {
                Some((addr, expires)) if *expires > Instant::now() => {
                    DirectoryReply::Found { addr: addr.clone() }
                }
                _ => reject("iroh_target_not_registered"),
            },
            DirectoryRequest::List => {
                let now = Instant::now();
                let mut entries: Vec<_> = self
                    .leases
                    .iter()
                    .filter(|(_, (_, expires))| *expires > now)
                    .map(|(name, (addr, expires))| DirectoryEntry {
                        name: name.clone(),
                        endpoint_id: addr.id,
                        relay: self.relay.clone(),
                        candidates: addr.ip_addrs().copied().collect(),
                        generation: self.generations.get(name).copied(),
                        lease_remaining_ms: (*expires - now).as_millis() as u64,
                    })
                    .collect();
                entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                DirectoryReply::List { entries }
            }
        }
    }
}

#[derive(Debug)]
struct RelayAccess(Vec<EndpointId>);

impl server::AccessControl for RelayAccess {
    async fn on_connect(&self, request: &server::ClientRequest) -> server::Access {
        if self.0.contains(&request.endpoint_id()) {
            server::Access::Allow
        } else {
            server::Access::Deny { reason: None }
        }
    }
}

pub(crate) fn run_rendezvous(path: &Path) -> Result<()> {
    let cfg: RendezvousConfig = profile(path)?;
    if cfg.registrations.is_empty() || !cfg.registrations.keys().all(|name| name_valid(name)) {
        return Err("iroh registration configuration requires NAMESPACE/NAME keys".into());
    }
    let key = identity(&cfg.key_file)?;
    let relay_key = rustls_pemfile::private_key(&mut BufReader::new(File::open(&cfg.relay_key)?))?
        .ok_or("missing P1 relay TLS key")?;
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(certificates(&cfg.relay_cert)?, relay_key)?;
    // The directory endpoint joins this relay like any other peer, so a profile
    // that publishes it there has to let it in as well.
    let mut admitted: Vec<EndpointId> = cfg
        .lookups
        .iter()
        .chain(cfg.registrations.values())
        .copied()
        .collect();
    if cfg.directory_relay.is_some() {
        admitted.push(key.public());
    }
    let mut relay_config = server::RelayConfig::new(network(cfg.relay_http, cfg.routable)?);
    relay_config.access = Arc::new(RelayAccess(admitted));
    relay_config.tls = Some(server::TlsConfig::new(
        network(cfg.relay_https, cfg.routable)?,
        server::CertConfig::Manual { server_config: tls },
    ));
    let mut config = server::ServerConfig::default();
    config.relay = Some(relay_config);
    config.quic = Some(server::QuicConfig::new(network(cfg.qad, cfg.routable)?));
    runtime()?.block_on(async {
        let directory = directory_endpoint(
            key,
            Some(network(cfg.bind, cfg.routable)?),
            cfg.directory_relay.as_ref(),
            cfg.routable,
        )
        .await?;
        let relay = server::Server::spawn(config).await?;
        let tls_addr = relay.https_addr().ok_or("missing P1 HTTPS relay")?;
        let qad = relay.quic_addr().ok_or("missing P1 QAD listener")?;
        let advertised = match cfg.advertise {
            Some(ip) => SocketAddr::new(ip, tls_addr.port()),
            None => tls_addr,
        };
        let expected_relay = match cfg.registry_relay.clone() {
            Some(url) => {
                directory_url_ok(&url, cfg.routable)?;
                url
            }
            None => format!("https://{advertised}").parse()?,
        };
        let registry = Arc::new(Mutex::new(Registry {
            owners: cfg.registrations, readers: cfg.lookups, leases: HashMap::new(),
            generations: HashMap::new(),
            relay: expected_relay, routable: cfg.routable,
        }));
        let registry_relay = cfg
            .registry_relay
            .as_ref()
            .map(|url| format!(" registry_relay={url}"))
            .unwrap_or_default();
        match &cfg.directory_relay {
            Some(relay) => log::info!(
                "iroh rendezvous ready relay_https={tls_addr} advertised={advertised} qad={qad} directory_relay={}{registry_relay}",
                relay.url
            ),
            None => log::info!(
                "iroh rendezvous ready relay_https={tls_addr} advertised={advertised} qad={qad}{registry_relay}"
            ),
        }
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                _ = tasks.join_next(), if !tasks.is_empty() => {},
                incoming = directory.accept(), if tasks.len() < MAX_SESSIONS => {
                    let incoming = incoming.ok_or("iroh directory stopped")?;
                    let registry = registry.clone();
                    tasks.spawn(async move {
                        let outcome = async {
                            let conn = timeout(IO, incoming).await??;
                            let (mut send, mut read) = timeout(IO, conn.accept_bi()).await??;
                            let request: DirectoryRequest = frame_get(&mut read, MAX_DIRECTORY).await?;
                            let limit = request.reply_limit();
                            let reply = registry.lock().map_err(|_| "iroh directory lock failed")?.request(conn.remote_id(), request);
                            frame_put(&mut send, &reply, limit).await?;
                            timeout(IO, send.stopped()).await??;
                            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
                        }.await;
                        if outcome.is_err() { log::debug!("iroh directory request ended without reply"); }
                    });
                }
            }
        }
    })
}

use mapping as lease_driver;
/// The socket and gateway one lease belongs to. A lease is only valid for the
/// link that asked for it: the same external port published for a different
/// gateway or a different listening socket is a different promise.
pub(crate) use mapping::{renew_after, Lease, Link, ReleaseFact};

struct ReceiverMapping {
    /// The link as the machine is right now, re-read on every tick.
    link: Option<Link>,
    /// The lease this daemon holds, on the link it was asked on.
    lease: Option<Lease>,
    /// The listening socket the daemon was bound to. A socket pinned to one
    /// address only belongs to a link whose local address is that address.
    bind: SocketAddrV4,
    /// Whether the address we hold may be published. A gateway that stopped
    /// answering withdraws the candidate without giving the lease back: one lost
    /// packet is not evidence that the mapping is gone.
    publish: bool,
    /// How many ticks in a row the machine reported no link at all. One miss is a
    /// transient read, not a network change.
    misses: u8,
    /// How many renewals in a row went unanswered. The lease stays ours until it
    /// expires, so a burst of lost packets must not take the candidate down.
    unanswered: u8,
    /// When the WAN address is looked up again. That clock is independent of the
    /// lease: the address can change while the port does not.
    address_due: Instant,
}

impl ReceiverMapping {
    fn new(receiver: &Endpoint) -> Option<Self> {
        let bind = receiver
            .bound_sockets()
            .into_iter()
            .find_map(|addr| match addr {
                SocketAddr::V4(addr) if !addr.ip().is_loopback() => NonZeroU16::new(addr.port())
                    .map(|port| SocketAddrV4::new(*addr.ip(), port.into())),
                _ => None,
            })?;
        let mut mapping = Self {
            link: None,
            lease: None,
            bind,
            publish: false,
            misses: 0,
            unanswered: 0,
            address_due: Instant::now(),
        };
        mapping.link = mapping.observe();
        Some(mapping)
    }

    /// The link as the machine is right now: the gateway it would reach, the
    /// local address that reaches it, and the port this daemon listens on.
    fn observe(&self) -> Option<Link> {
        let router = netwatch::interfaces::HomeRouter::new()?;
        let (IpAddr::V4(gateway), Some(IpAddr::V4(local))) = (router.gateway, router.my_ip) else {
            return None;
        };
        if local.is_unspecified() || local.is_loopback() {
            return None;
        }
        if !self.bind.ip().is_unspecified() && *self.bind.ip() != local {
            return None;
        }
        Some(Link {
            source: local,
            gateway,
            local_port: self.port(),
        })
    }

    fn port(&self) -> NonZeroU16 {
        NonZeroU16::new(self.bind.port()).expect("a listening socket has a non-zero port")
    }

    /// The external address to publish: the lease, and only while it is still
    /// held on the link the machine has.
    fn published(&self) -> Option<SocketAddrV4> {
        let lease = self.lease.as_ref()?;
        (self.publish && self.link == Some(lease.link) && lease.live(Instant::now()))
            .then_some(lease.external)
    }

    /// Bring the lease in line with the link the machine has now.
    ///
    /// Three outcomes, each one observable: the lease is still on this link and
    /// gets renewed; the link changed and the old lease is released (or reported
    /// as expiry-bound when it can no longer be reached); or there is no lease
    /// yet and one is asked for.
    async fn settle(&mut self) -> Option<ReleaseFact> {
        let observed = self.observe();
        // A read that finds no gateway at all is the shape a transient interface
        // blip takes. Acting on the first one would tear down a healthy lease and
        // take a new external port for no reason, so it takes two in a row.
        if observed.is_none() && self.link.is_some() {
            self.misses = self.misses.saturating_add(1);
            if self.misses < 2 {
                return None;
            }
        } else {
            self.misses = 0;
        }
        if observed != self.link {
            self.link = observed;
            self.publish = false;
            if let Some(held) = self.lease.take() {
                let fact = lease_driver::release(&held)
                    .await
                    .unwrap_or(ReleaseFact::ExpiryBound);
                return Some(fact);
            }
        }
        let Some(link) = self.link else {
            self.lease = None;
            return None;
        };
        if let Some(held) = &self.lease {
            if held.link != link || !held.live(Instant::now()) {
                self.lease = None;
            }
        }
        let Some(held) = self.lease.clone() else {
            self.publish = false;
            // Nothing is taken before the await: a cancelled acquire simply leaves
            // the field as it was.
            self.lease = lease_driver::acquire(&link).await.ok();
            self.publish = self.lease.is_some();
            self.address_due = Instant::now() + ADDRESS_REFRESH;
            return None;
        };
        // The WAN address gets its own clock. Waiting for a renewal to notice it
        // is not enough: renewals only happen every half a lease, so a re-lease
        // that keeps the port would stay wrong for that long.
        if Instant::now() >= self.address_due {
            if let Ok(Some(address)) = lease_driver::external_address(&link, held.protocol).await {
                self.address_due = Instant::now() + ADDRESS_REFRESH;
                if address != *held.external.ip() {
                    log::info!(
                        "iroh receiver mapping address={} (was {})",
                        address,
                        held.external.ip()
                    );
                    self.lease = Some(Lease {
                        external: std::net::SocketAddrV4::new(address, held.external.port()),
                        ..held.clone()
                    });
                }
            }
        }
        let Some(held) = self.lease.clone() else {
            return None;
        };
        if Instant::now() < held.due_at {
            return None;
        }
        match lease_driver::renew(&held).await {
            // Still held (or the gateway moved the port): both are a lease this
            // daemon may publish. A moved port is not given back -- the old one no
            // longer exists on the gateway, and a zero-lifetime request is keyed
            // on our internal port, which now maps to the lease we just adopted.
            Ok(lease_driver::Renewal::Held(refreshed))
            | Ok(lease_driver::Renewal::Moved(refreshed)) => {
                self.lease = Some(refreshed);
                self.publish = true;
                self.unanswered = 0;
            }
            // The gateway said, in words, that it no longer holds this mapping.
            // That is the one case where giving it back is both meaningful and
            // ours to do.
            Ok(lease_driver::Renewal::Refused(_)) => {
                self.publish = false;
                self.unanswered = 0;
                let fact = lease_driver::release(&held)
                    .await
                    .unwrap_or(ReleaseFact::ExpiryBound);
                self.lease = None;
                return Some(fact);
            }
            // No reply after retransmitting, or a malformed one: neither says the
            // mapping is gone, and until the lease expires it is still ours by
            // RFC 6886. So the entry stays and the candidate stays published: it
            // only comes down after `UNANSWERED_LIMIT` rounds in a row, and even
            // then the lease is kept and retried every tick until it expires.
            // The retry is scheduled on the short clock, not on half a lease --
            // otherwise the one retry this allows would land exactly at expiry.
            Ok(lease_driver::Renewal::Unreachable) | Err(_) => {
                self.unanswered = self.unanswered.saturating_add(1);
                self.publish = self.unanswered < UNANSWERED_LIMIT;
                self.lease = Some(Lease {
                    due_at: Instant::now() + RENEW,
                    ..held
                });
            }
        }
        None
    }

    /// Give the lease back and report only what the driver can show.
    async fn release(&mut self) -> Option<ReleaseFact> {
        let held = self.lease.take()?;
        Some(
            lease_driver::release(&held)
                .await
                .unwrap_or(ReleaseFact::ExpiryBound),
        )
    }
}

async fn register(
    ep: &Endpoint,
    dial: &DirectoryDial,
    cfg: &DaemonConfig,
    addr: EndpointAddr,
    mapped: Option<SocketAddrV4>,
    generation: Option<u64>,
    budget: Duration,
) -> Result<Instant> {
    let mut addrs: Vec<TransportAddr> = addr
        .ip_addrs()
        .copied()
        .chain(mapped.map(SocketAddr::V4))
        .filter(|ip| ip.port() != 0 && candidate_ok(*ip, cfg.routable).is_ok())
        .map(TransportAddr::Ip)
        .collect();
    if addrs.is_empty() {
        return Err("missing daemon IP candidate".into());
    }
    addrs.push(TransportAddr::Relay(cfg.relay.url.clone()));
    let addr = EndpointAddr::from_parts(addr.id, addrs);
    match directory_call(
        ep,
        dial,
        DirectoryRequest::Register {
            name: cfg.name.clone(),
            addr,
            generation,
        },
        cfg.routable,
        budget,
    )
    .await?
    {
        DirectoryReply::Registered => Ok(Instant::now() + LEASE),
        _ => Err("unexpected iroh directory registration response".into()),
    }
}

/// The registration sequence this daemon is on.
///
/// It is wall-clock milliseconds, so it survives a restart: a daemon that comes
/// back keeps a sequence above what it left behind, and the directory never
/// reads its first write as a slow old one. Within a run every write is at
/// least as new as the one before, and the directory refuses anything older
/// than what it has already accepted, which is what keeps a slow old write from
/// undoing a withdrawal. Two writes in the same millisecond take the same
/// number, which the directory accepts as a repeat.
#[derive(Clone, Copy)]
struct RegistrationSequence(u64);

impl RegistrationSequence {
    fn start() -> Self {
        Self(utc_ms())
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.saturating_add(1).max(utc_ms());
        self.0
    }
}

/// The fixed/wildcard daemon's mapping generation. With mapping off it still
/// sends the legacy frame, which older directories can parse. Explicit roaming
/// always sends a generation to fence writes from its previous endpoint.
fn registration_generation(cfg: &DaemonConfig, sequence: &mut RegistrationSequence) -> Option<u64> {
    cfg.gateway_port_mapping.then(|| sequence.next())
}

fn registration_budget(expires: &Mutex<Instant>) -> Duration {
    let remaining = expires
        .lock()
        .map(|when| when.saturating_duration_since(Instant::now()))
        .unwrap_or(DIRECTORY_CONNECT);
    if remaining.is_zero() {
        DIRECTORY_CONNECT
    } else {
        renewal_budget(remaining)
    }
}

async fn renew_registration(
    directory: Endpoint,
    dial: DirectoryDial,
    cfg: DaemonConfig,
    data: Endpoint,
    expires: Arc<Mutex<Instant>>,
    mut sequence: RegistrationSequence,
    mut mapping: Option<ReceiverMapping>,
    mut stop: oneshot::Receiver<()>,
) {
    let mut published = None;
    loop {
        // Work first, then wait: the lease is settled on the link the machine
        // has now, and only an address still held on that link is published.
        //
        // Every await in here races the stop signal. A gateway call that hangs
        // must not run out the shutdown budget: if it did, the task would be cut
        // off mid-flight and the lease would stay on the gateway until it
        // expired.
        if let Some(mapping) = &mut mapping {
            let settled = tokio::select! {
                biased;
                _ = &mut stop => break,
                settled = mapping.settle() => settled,
            };
            if let Some(fact) = settled {
                log::info!("iroh receiver mapping release={}", fact.label());
            }
        }
        let mapped = mapping.as_ref().and_then(|mapping| mapping.published());
        if mapped != published {
            log::info!(
                "iroh receiver mapping candidate={}",
                mapped
                    .map(|addr| addr.to_string())
                    .unwrap_or_else(|| "-".into())
            );
            published = mapped;
        }
        let budget = registration_budget(&expires);
        let generation = registration_generation(&cfg, &mut sequence);
        let registered = tokio::select! {
            biased;
            _ = &mut stop => break,
            result = register(&directory, &dial, &cfg, data.addr(), mapped, generation, budget) => result,
        };
        match registered {
            Ok(deadline) => {
                if let Ok(mut when) = expires.lock() {
                    *when = deadline;
                }
            }
            Err(err) => log::info!("iroh directory renewal failed: {err}"),
        }
        // One wait, capped by the heartbeat and cut short by shutdown.
        tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = tokio::time::sleep(RENEW) => {},
        }
    }
    // Leave in an order that keeps the gateway entry honest: give the lease back
    // first -- one packet, and the only thing that frees the mapping before it
    // expires -- then withdraw the registration. Both stay inside whatever the
    // caller's budget has left.
    if let Some(fact) = match &mut mapping {
        Some(mapping) => mapping.release().await,
        None => None,
    } {
        log::info!("iroh receiver mapping release={} exit", fact.label());
    }
    // The withdrawal takes a number after every write that preceded it, so the
    // directory refuses any of them that is still on the wire when this lands.
    let generation = registration_generation(&cfg, &mut sequence);
    if let Err(err) = register(&directory, &dial, &cfg, data.addr(), None, generation, IO).await {
        log::info!("iroh directory mapping withdrawal failed: {err}");
    }
}

fn daemon_shutdown(enabled: bool) -> io::Result<impl Future<Output = ()>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let signals = enabled
            .then(|| {
                Ok::<_, io::Error>((
                    signal(SignalKind::interrupt())?,
                    signal(SignalKind::terminate())?,
                ))
            })
            .transpose()?;
        Ok(async move {
            if let Some((mut interrupt, mut terminate)) = signals {
                tokio::select! {
                    _ = interrupt.recv() => {},
                    _ = terminate.recv() => {},
                }
            }
        })
    }
    #[cfg(windows)]
    {
        let signal = enabled.then(tokio::signal::windows::ctrl_c).transpose()?;
        Ok(async move {
            if let Some(mut signal) = signal {
                signal.recv().await;
            }
        })
    }
}

async fn await_route(conn: &Connection, routable: bool) -> Result<Route> {
    for _ in 0..20 {
        if let Ok(selected) = route(conn, routable) {
            return Ok(selected);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    route(conn, routable)
}

fn route(conn: &Connection, routable: bool) -> Result<Route> {
    let paths = conn.paths();
    let observed = paths.iter().find(|path| path.is_selected());
    let observed = observed.as_ref().map(|path| path.remote_addr());
    match observed {
        Some(TransportAddr::Relay(_)) => Ok(Route::Relay),
        Some(TransportAddr::Ip(ip)) if network(*ip, routable).is_ok() => Ok(Route::Direct),
        Some(TransportAddr::Ip(_)) if routable => Err("iroh has no usable path".into()),
        _ => Err("iroh has no usable loopback path".into()),
    }
}

/// Operator commands for the local admission policy: who may attach, and how to
/// take that away again. Everything is written through the same durable save the
/// daemon uses, so a command that returns has the marker on disk.
pub(crate) fn run_policy(action: crate::input::PolicyAction, path: &Path) -> Result<()> {
    use crate::input::PolicyAction;

    let cfg: DaemonConfig = profile(path)?;
    let policy_path = cfg
        .policy_file
        .ok_or("iroh daemon profile names no policy_file")?;
    let _locked = PolicyLock::acquire(&policy_path)?;
    let now = utc_ms();
    let mut policy: admission::Policy = match File::open(&policy_path) {
        Ok(file) => serde_json::from_reader(file)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => admission::Policy::default(),
        Err(err) => return Err(err.into()),
    };

    let subject = |subject: Option<String>, key: Option<PathBuf>| -> Result<EndpointId> {
        match (subject, key) {
            (Some(hex), None) => hex
                .parse()
                .map_err(|_| "subject is not an endpoint id".into()),
            (None, Some(key)) => Ok(identity(&key)?.public()),
            _ => Err("give exactly one of --subject or --subject-key".into()),
        }
    };

    match action {
        PolicyAction::List => {
            println!(
                "policy {} (allow={} revoked={} terminate={})",
                policy_path.display(),
                policy.allow.len(),
                policy.revoked.len(),
                policy.terminate.len()
            );
            for id in &policy.allow {
                let party = policy.parties.iter().find(|party| party.id == *id);
                let note = party.map(|party| party.note.as_str()).unwrap_or("");
                let registered = party
                    .map(|party| party.registered_ms)
                    .filter(|ms| *ms > 0)
                    .map(|ms| iso_ms(ms))
                    .unwrap_or_else(|| "未核".to_owned());
                println!(
                    "allow {id} fingerprint={} registered={registered} note={note}{}{}",
                    fingerprint(id),
                    if policy.revoked.contains(id) {
                        " revoked"
                    } else {
                        ""
                    },
                    if policy.terminate.contains(id) {
                        " terminate"
                    } else {
                        ""
                    }
                );
            }
            for id in &policy.revoked {
                if !policy.allow.contains(id) {
                    println!("revoked {id} fingerprint={}", fingerprint(id));
                }
            }
        }
        PolicyAction::Admit {
            subject: hex,
            subject_key,
            note,
        } => {
            let id = subject(hex, subject_key)?;
            if policy.revoked.contains(&id) || policy.terminate.contains(&id) {
                return Err(format!(
                    "{id} is still revoked on disk; clear its revocation before admitting it again"
                )
                .into());
            }
            policy.allow.insert(id);
            policy.note(id, &note, now);
            save(&policy_path, &policy)?;
            println!("admitted {id} fingerprint={}", fingerprint(&id));
        }
        PolicyAction::Revoke {
            subject: hex,
            subject_key,
            note,
        } => {
            let id = subject(hex, subject_key)?;
            policy.allow.insert(id);
            policy.revoked.insert(id);
            policy.note(id, &note, now);
            save(&policy_path, &policy)?;
            println!(
                "revoked {id}: new sessions and renewals are refused; live sessions run to their lease end"
            );
        }
        PolicyAction::Emergency {
            subject: hex,
            subject_key,
            note,
        } => {
            let id = subject(hex, subject_key)?;
            policy.allow.insert(id);
            policy.revoked.insert(id);
            policy.terminate.insert(id);
            policy.note(id, &note, now);
            save(&policy_path, &policy)?;
            println!("emergency {id}: revoked on disk, live sessions are terminated");
        }
    }
    Ok(())
}

/// Holds the policy file's lock for the whole read, change and save, so two
/// operators cannot overwrite each other's markers with a stale snapshot.
struct PolicyLock(#[allow(dead_code)] File);

#[cfg(unix)]
impl PolicyLock {
    fn acquire(policy_path: &Path) -> io::Result<Self> {
        let mut lock = policy_path.as_os_str().to_owned();
        lock.push(".lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(Path::new(&lock))?;
        // SAFETY: flock(2) on a descriptor this process owns; the lock is released
        // when the file closes.
        if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(file))
    }
}

#[cfg(not(unix))]
impl PolicyLock {
    /// Windows has no `flock(2)` on this lane yet. The lock file is still created
    /// so an operator sees the path, but the read-modify-write is not serialised
    /// on this platform; the daemon's own saves stay single-writer because they
    /// run inside one process.
    fn acquire(policy_path: &Path) -> io::Result<Self> {
        let mut lock = policy_path.as_os_str().to_owned();
        lock.push(".lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(Path::new(&lock))?;
        Ok(Self(file))
    }
}

fn save(path: &Path, policy: &admission::Policy) -> Result<()> {
    admission::save_policy(path, policy).map_err(
        |err| -> Box<dyn std::error::Error + Send + Sync> {
            match err {
                admission::PersistenceError::NotWritten(err) => {
                    format!("the policy was not written: {err}").into()
                }
                admission::PersistenceError::DurabilityUnconfirmed(err) => {
                    format!("the policy was replaced but its durability is unconfirmed: {err}")
                        .into()
                }
            }
        },
    )
}

fn fingerprint(id: &EndpointId) -> String {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(id.as_bytes());
    hex_prefix(&digest, 16)
}

fn hex_prefix(bytes: &[u8], take: usize) -> String {
    bytes
        .iter()
        .take(take)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn iso_ms(ms: u64) -> String {
    let seconds = ms / 1000;
    let (days, rem) = (seconds / 86_400, seconds % 86_400);
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Days since the epoch, civil from day number (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

struct DaemonEndpointFactory {
    key: SecretKey,
    alpns: Vec<&'static [u8]>,
    transport: RelayTransport,
    shared: bool,
    routable: bool,
}

impl DaemonEndpointFactory {
    fn new(key: SecretKey, cfg: &DaemonConfig, dial: &DirectoryDial) -> Result<Self> {
        let mut alpns = vec![CONTROL_ALPN];
        if cfg.probe_direct_via_relay {
            alpns.push(DIRECT_PROBE_ALPN);
        }
        let transport = match &dial.relay {
            Some(relay) => {
                alpns.push(DIRECTORY_ALPN);
                shared_relay(&cfg.relay, relay, cfg.routable)?
            }
            None => lane_relay(&cfg.relay, cfg.routable)?,
        };
        Ok(Self {
            key,
            alpns,
            transport,
            shared: dial.relay.is_some(),
            routable: cfg.routable,
        })
    }

    async fn bind(&self, bind: SocketAddr) -> Result<(Endpoint, Endpoint)> {
        let directory = if self.shared {
            None
        } else {
            Some(directory_endpoint(self.key.clone(), Some(bind), None, self.routable).await?)
        };
        let data = self.bind_data(bind).await?;
        Ok((directory.unwrap_or_else(|| data.clone()), data))
    }

    async fn bind_data(&self, bind: SocketAddr) -> Result<Endpoint> {
        endpoint_on(
            self.key.clone(),
            Some(bind),
            &self.alpns,
            Some(self.transport.clone()),
            self.routable,
        )
        .await
    }
}

#[derive(Clone)]
struct ServingEndpoint {
    data: Endpoint,
    lanes: Option<Arc<roaming::LongLanes>>,
}

async fn accept_daemon(
    endpoint: &mut watch::Receiver<Option<ServingEndpoint>>,
) -> Option<(ServingEndpoint, iroh::endpoint::Incoming)> {
    loop {
        let data = endpoint.borrow_and_update().clone();
        if let Some(data) = data {
            tokio::select! {
                biased;
                changed = endpoint.changed() => changed.ok()?,
                incoming = data.data.accept() => {
                    if let Some(incoming) = incoming {
                        return Some((data, incoming));
                    }
                    endpoint.changed().await.ok()?;
                }
            }
        } else {
            endpoint.changed().await.ok()?;
        }
    }
}

pub(crate) fn run_daemon(path: &Path) -> Result<()> {
    let cfg: DaemonConfig = profile(path)?;
    cfg.check_frame_budget()?;
    cfg.check_gateway_port_mapping()?;
    let frame_timeout = cfg.frame_timeout();
    if !name_valid(&cfg.name) || cfg.allow.is_empty() {
        return Err("iroh daemon requires a name and an explicit ping allowlist".into());
    }
    if cfg.probe_direct_via_relay && !cfg.routable {
        return Err("iroh probe_direct_via_relay requires routable mode".into());
    }
    let bind = cfg.fixed_bind()?;
    let key = identity(&cfg.key_file)?;
    let id = key.public();
    let dial = cfg.directory.dial(cfg.routable)?;
    let factory = DaemonEndpointFactory::new(key, &cfg, &dial)?;
    runtime()?.block_on(async {
        let mut sequence = RegistrationSequence::start();
        let (first, deadline) = if let Some(bind) = bind {
            let (directory, data) = factory.bind(bind).await?;
            timeout(CONNECT, data.online()).await?;
            let generation = registration_generation(&cfg, &mut sequence);
            let deadline = register(
                &directory,
                &dial,
                &cfg,
                data.addr(),
                None,
                generation,
                DIRECTORY_CONNECT,
            )
            .await?;
            (Some((directory, data)), deadline)
        } else {
            (None, Instant::now())
        };
        // Say which of the two "no mapping" states this is: an operator who turned
        // the switch on and sees no candidate line has nothing else to go on.
        let mapping = if cfg.gateway_port_mapping {
            match first.as_ref().and_then(|(_, data)| ReceiverMapping::new(data)) {
                Some(mapping) => {
                    log::info!(
                        "iroh receiver mapping enabled bind={} link={:?}",
                        mapping.bind,
                        mapping.link.map(|link| format!("{} via {}", link.source, link.gateway))
                    );
                    Some(mapping)
                }
                None => {
                    log::info!(
                        "iroh receiver mapping off: no non-loopback UDP socket to map (switch is on)"
                    );
                    None
                }
            }
        } else {
            None
        };
        let mapping_enabled = mapping.is_some();
        let auto = first.is_none();
        let managed_shutdown = mapping_enabled || auto;
        let shutdown = daemon_shutdown(managed_shutdown)?;
        tokio::pin!(shutdown);
        let mut draining = false;
        let mut woke = false;
        let mut stopped_at: Option<tokio::time::Instant> = None;
        let mut drain_deadline = tokio::time::Instant::now();
        // Connections this daemon is serving right now. The drain closes them:
        // a blocked reader on this side returns at once instead of waiting for
        // its own read timeout, and the peer sees a close rather than silence.
        let serving: Arc<Mutex<Vec<Arc<Connection>>>> = Arc::default();
        // One async block whose body IS the closing loop. Wrapping the body in a
        // second `async move` would make this future resolve to that inner future
        // instead of running it, so `close` would never be called.
        let wake = {
            let closed = serving.clone();
            async move {
                let connections = std::mem::take(&mut *closed.lock().unwrap());
                for connection in connections {
                    connection.close(0u8.into(), b"rdog daemon shutdown");
                }
            }
        };
        tokio::pin!(wake);
        let allow = Arc::new(cfg.allow.clone());
        let routable = cfg.routable;
        let admission = match &cfg.policy_file {
            Some(path) => Some(Arc::new(Mutex::new(admission::Admission::new(
                path.clone(),
                id,
            )))),
            None => None,
        };
        if let Some(state) = admission.clone() {
            tokio::spawn(lease_sweeper(state));
        }
        let expires = Arc::new(Mutex::new(deadline));
        let probe_gate = Arc::new(DirectProbeGate {
            allow: allow.clone(),
            admission: admission.clone(),
            expires: expires.clone(),
            slots: Semaphore::new(MAX_DIRECT_PROBES),
        });
        let probe_relay = cfg.relay.url.clone();
        let (stop, stopped) = oneshot::channel();
        // Held here so the signal can release the renewal task at once: the
        // withdraw and the lease release have to run while the drain budget is
        // still whole, not after it has been spent waiting for sessions.
        let mut stop = Some(stop);
        let (publisher, mut endpoint) =
            watch::channel(first.as_ref().map(|(_, data)| ServingEndpoint {
                data: data.clone(),
                lanes: None,
            }));
        let lease = expires.clone();
        let mut renewal = tokio::spawn(async move {
            if let Some((directory, data)) = first {
                log_daemon_registered(&cfg);
                let _publisher = publisher;
                renew_registration(directory, dial, cfg, data, lease, sequence, mapping, stopped)
                    .await;
                Ok(())
            } else {
                roaming::run(factory, dial, cfg, lease, sequence, publisher, stopped).await
            }
        });
        let mut tasks = JoinSet::new();
        let outcome = loop {
            tokio::select! {
                // Fixed daemons without receiver mapping retain their signal behavior.
                biased;
                _ = &mut shutdown, if managed_shutdown && !draining => {
                    // One absolute deadline for the whole exit: stop accepting,
                    // wake the readers this daemon owns, and let the renewal
                    // task's withdraw and release fit inside what is left.
                    draining = true;
                    drain_deadline = tokio::time::Instant::now() + SHUTDOWN_BUDGET;
                    stopped_at = Some(tokio::time::Instant::now());
                    if let Some(stop) = stop.take() {
                        let _ = stop.send(());
                    }
                },
                // Draining after a signal: live sessions get one bounded budget
                // that the renewal task shares, then the daemon leaves.
                _ = &mut wake, if draining && !woke => {
                    woke = true;
                },
                // Every session this daemon had is already gone: there is nothing
                // left for the budget to cover, so the exit happens now instead of
                // sitting out the rest of it.
                _ = tokio::time::sleep(Duration::ZERO), if draining && tasks.is_empty() => break Ok(()),
                _ = tokio::time::sleep_until(drain_deadline), if draining => break Ok(()),
                _ = tasks.join_next(), if !tasks.is_empty() => {},
                result = &mut renewal, if auto && !draining => break result?,
                // Nothing new is accepted once the drain has started: the budget
                // is for the sessions that are already admitted.
                incoming = accept_daemon(&mut endpoint), if !draining && tasks.len() < MAX_SESSIONS => {
                    let Some((ServingEndpoint { data, lanes }, incoming)) = incoming else {
                        if auto {
                            break (&mut renewal).await?;
                        }
                        break Err("iroh daemon stopped".into());
                    };
                    let allow = allow.clone();
                    let expires = expires.clone();
                    let admission = admission.clone();
                    let probe_gate = probe_gate.clone();
                    let probe_relay = probe_relay.clone();
                    let serving = serving.clone();
                    tasks.spawn(async move {
                        let conn = match timeout(IO, incoming).await {
                            Ok(Ok(conn)) => Arc::new(conn),
                            Ok(Err(err)) => {
                                log::info!("iroh control connection failed: {err}");
                                return;
                            }
                            Err(_) => {
                                log::info!("iroh control connection failed: connect timeout");
                                return;
                            }
                        };
                        serving.lock().unwrap().push(Arc::clone(&conn));
                        let outcome = async {
                            if conn.alpn() == DIRECTORY_ALPN {
                                // This endpoint carries the directory client, not a
                                // directory server: say so instead of serving a line
                                // the peer's lookup would drift into.
                                log::info!(
                                    "iroh directory alpn not served peer={}",
                                    conn.remote_id()
                                );
                                conn.close(UNSERVED_CODE.into(), UNSERVED.as_bytes());
                                return Ok(());
                            }
                            if conn.alpn() == DIRECT_PROBE_ALPN {
                                let peer = conn.remote_id();
                                let target = EndpointAddr::from_parts(
                                    peer, [TransportAddr::Relay(probe_relay)],
                                );
                                // 回拨之后在那条连接上回答一行 `@ping` (RAI-1205): 原请求方靠
                                // 这条回执确认"同一个身份为这次请求回了话"。旧客户端不发这行,
                                // 超时后连接照旧被持有到前向探针结束, 打洞语义不变。
                                let reverse = async {
                                    let back = dial_direct_probe_reverse(
                                        &conn,
                                        RELAY_CONNECT,
                                        data.connect(target, DIRECT_PROBE_RETURN_ALPN),
                                    )
                                    .await;
                                    if let Some(back) = back.as_ref() {
                                        if let Err(err) =
                                            serve_probe_return(back, &probe_gate, frame_timeout).await
                                        {
                                            log::info!(
                                                "iroh direct probe reverse serve skipped peer={peer}: {err}"
                                            );
                                        }
                                    }
                                    back
                                };
                                return serve_direct_probe(
                                    &conn,
                                    &probe_gate,
                                    routable,
                                    frame_timeout,
                                    reverse,
                                ).await;
                            }
                            log::info!("iroh connection accepted peer={}", conn.remote_id());
                            let (send, read) = timeout(IO, conn.accept_bi()).await??;
                            let route = route(&conn, routable);
                            let path = route.as_ref().map(|route| route.label()).unwrap_or("pending");
                            let live = expires.lock().ok().is_some_and(|at| *at > Instant::now());
                            // The admitted lane answers to the policy file: a party the
                            // operator admitted there may not be in the static ping
                            // allowlist, and refusing it here would make `rdog policy
                            // admit` useless until the next daemon restart. Ask the
                            // policy before a task slot is taken, otherwise every
                            // dialling peer would hold one through the handshake.
                            let known = allow.contains(&conn.remote_id())
                                || identity_admitted(&admission, conn.remote_id());
                            if !live || !known {
                                log::info!("iroh admission deny path={path} handler_entries=0");
                                conn.close(DENIED_CODE.into(), DENIED.as_bytes());
                                return Ok(());
                            }
                            let transport = ControlTransport::Iroh(IrohLineTransport::new(
                                send,
                                read,
                                frame_timeout,
                            ));
                            let peer = conn.remote_id();
                            let served = match admission {
                                Some(state) => {
                                    let tracking = lanes.map(|lanes| (lanes, conn.clone()));
                                    let probe = conn.clone();
                                    // 事件订阅必须在读写开始**之前**建立: 否则 open 到第一次
                                    // 采样之间发生的那次迁移与那次关闭都收不到 (§4.2)。
                                    let ledger = RelayLedger::start(&conn);
                                    tokio::task::spawn_blocking(move || {
                                        let sampler = PathSampler::Lane {
                                            conn: &probe,
                                            routable,
                                            ledger: Some(&ledger),
                                        };
                                        let mut gate =
                                            BulkPathGate::new(ADMITTED_LANE_PATH_CAPABILITY);
                                        serve_admitted(
                                            transport, peer, path, state, &sampler, &mut gate,
                                            tracking,
                                        )
                                    })
                                    .await?
                                }
                                // 默认 lane 不承载 bulk (裁定 F): 没有租约与主体判定的入口上
                                // 不放字节, 也就不需要路径采样。
                                None => tokio::task::spawn_blocking(move || {
                                    serve_ping(transport, path, || Ok(()))
                                })
                                .await?,
                            };
                            match served {
                                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                                    log::info!("iroh admitted lane refused: {err}");
                                    conn.close(DENIED_CODE.into(), DENIED.as_bytes());
                                }
                                Err(err) => {
                                    log::info!("iroh control connection ended without a reply: {err}")
                                }
                                Ok(()) => {
                                    // The peer reads the last frame before it closes
                                    // the connection; closing from this side would
                                    // discard a reply that is still in flight.
                                    let _ = timeout(IO, conn.closed()).await;
                                }
                            }
                            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
                        }.await;
                        // The handle goes away with the task in every case, so the
                        // shutdown wake only ever closes connections that are still
                        // live and the vector cannot grow with finished sessions.
                        serving
                            .lock()
                            .unwrap()
                            .retain(|entry| !Arc::ptr_eq(entry, &conn));
                        if let Err(err) = outcome {
                            log::info!("iroh control connection failed: {err}");
                        }
                    });
                }
            }
        };
        if mapping_enabled || (auto && draining) {
            // The withdraw and the lease release come out of the same absolute
            // deadline the drain was given, not out of a second budget. The stop
            // was already sent when the signal arrived, so this only waits for
            // what is left of that budget.
            if let Some(stop) = stop.take() {
                let _ = stop.send(());
            }
            // One budget whether a signal started this or the accept loop simply
            // ended: a plain exit must not drop the renewal task on the floor and
            // leave a mapping on the gateway for the rest of its lifetime.
            let left = stopped_at
                .map(|at| at + SHUTDOWN_BUDGET)
                .unwrap_or_else(|| tokio::time::Instant::now() + SHUTDOWN_BUDGET)
                .saturating_duration_since(tokio::time::Instant::now());
            if timeout(left, renewal).await.is_err() {
                // Say what actually happened: the task was cut off, nothing more.
                // Whether the lease was given back is only ever reported by the
                // `release=` line the task itself logs.
                if mapping_enabled {
                    log::info!("iroh receiver mapping shutdown=cut_off");
                } else {
                    log::info!("iroh network shutdown=cut_off");
                }
            }
        }
        // Whatever ended the loop, close and drop the remaining connections.
        for connection in std::mem::take(&mut *serving.lock().unwrap()) {
            connection.close(0u8.into(), b"rdog daemon shutdown");
        }
        outcome
    })
}

fn log_daemon_registered(cfg: &DaemonConfig) {
    log::info!(
        "iroh daemon registered pty={}",
        if cfg.policy_file.is_some() {
            "admitted (ping + pty + bulk)"
        } else {
            "ping-only (bulk needs an admitted lane)"
        }
    );
}

/// lane 收尾时记一行"连接怎么关的": 排障要靠对端给的关闭原因, 而不是"我们猜它死了"。
fn log_lane_closed(conn: &Connection, session: &str) {
    match conn.close_reason() {
        Some(reason) => log::info!("{LANE_CLOSED} session={session} reason={reason:?}"),
        None => log::info!("{LANE_CLOSED} session={session} reason=<stream ended>"),
    }
}

/// 未开准入策略时的默认 lane: 只答一次 `@ping`。
///
/// bulk 只走准入 lane —— 那条路径上有租约与主体判定; 这个入口没有, 所以它连字节都不收
/// (拒绝码由 `DEFAULT_LANE_PATH_CAPABILITY` 查表得到)。
fn serve_ping(
    mut transport: ControlTransport,
    path: &'static str,
    authorize: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let line = transport
        .read_message()?
        .ok_or(io::ErrorKind::UnexpectedEof)?;
    authorize()?;
    let request = readonly_request(&line)?;
    let outcome = execute_ping(request.request_id, "");
    if let Some(id) = request.request_id {
        log::info!("iroh ping dispatch path={path} id={id}");
    }
    ControlPeerSession::new("iroh-readonly").dispatch_outcome(outcome, &mut transport)?;
    transport.close()
}

pub(crate) fn run_control(path: &Path, name: &str, line: &str) -> Result<()> {
    let request = ping_request(line)?;
    if !name_valid(name) {
        return Err("iroh target must be NAMESPACE/NAME".into());
    }
    let cfg: ClientConfig = profile(path)?;
    let direct_budget = cfg.ping_direct_budget()?;
    let key = identity(&cfg.key_file)?;
    let bind = bind_addr(cfg.bind, cfg.routable)?;
    runtime()?.block_on(async {
        let addr = lookup_peer(&cfg, &key, bind, name, None).await?;
        if cfg.probe_direct_via_relay {
            let _relay_lock = relay_client_lock(&key, &cfg.relay.url, false)?;
            direct_ping_probe(
                key,
                bind,
                &addr,
                &cfg,
                direct_budget,
                line,
                request.request_id,
                |reply| println!("{}", reply.line),
            )
            .await?;
            return Ok(());
        }
        let (data, conn, actual, _relay_lock) =
            connect_with_path(&key, Some(bind), &addr, &cfg, direct_budget, false).await?;
        log::info!("iroh_path={}", actual.label());
        let reply = exchange_ping(&conn, &cfg, line, request.request_id).await;
        publish_ping_and_close(data, reply, |reply| println!("{}", reply.line))
            .await
            .map(|_| ())
    })
}

struct PingReply {
    line: String,
    path: Option<Route>,
    rtt: Duration,
}

async fn exchange_ping(
    conn: &Connection,
    cfg: &ClientConfig,
    line: &str,
    request_id: Option<u64>,
) -> Result<PingReply> {
    let started = Instant::now();
    let reply = match timeout(IO, conn.open_bi()).await {
        Ok(Ok((send, read))) => {
            let mut transport =
                ControlTransport::Iroh(IrohLineTransport::new(send, read, cfg.frame_timeout()));
            let line = line.to_owned();
            tokio::task::spawn_blocking(move || {
                transport.write_message(&line)?;
                transport
                    .read_message()?
                    .ok_or(io::ErrorKind::UnexpectedEof.into())
            })
            .await?
        }
        Ok(Err(err)) => Err(io::Error::other(err)),
        Err(err) => Err(io::Error::other(err)),
    };
    let rtt = started.elapsed();
    let path = route(conn, cfg.routable).ok();
    if denied_close(conn).await {
        return Err(DENIED.into());
    }
    let reply = reply?;
    let body: serde_json::Value = serde_json::from_str(
        reply
            .strip_prefix("@response ")
            .ok_or("invalid iroh ping response")?,
    )?;
    let value = if let Some(id) = request_id {
        if body["id"].as_u64() != Some(id) {
            return Err("iroh ping response id mismatch".into());
        }
        &body["value"]
    } else {
        &body
    };
    if value["pong"].as_bool() != Some(true) {
        return Err("invalid iroh pong".into());
    }
    Ok(PingReply {
        line: reply,
        path,
        rtt,
    })
}

async fn publish_ping_and_close<T>(
    endpoint: Endpoint,
    reply: Result<T>,
    publish: impl FnOnce(&T),
) -> Result<T> {
    if let Ok(reply) = &reply {
        publish(reply);
    }
    endpoint.close().await;
    reply
}

// ---------------------------------------------------------------------------
// Admitted PTY lane
//
// The formal iroh entry answers ping only unless the daemon profile names an
// admission policy file; bulk rides the admitted lane and nowhere else. When the
// profile does name one, every connection presents a locally
// signed grant, the daemon serves the request through the same PTY runtime the
// other control lanes use, and one sweeper reclaims sessions whose lease ran out
// or whose peer was revoked, with no further request needed.
// ---------------------------------------------------------------------------

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(7);
const LEASE_TICK: Duration = Duration::from_millis(200);
const DEFAULT_LEASE_TTL_MS: u64 = 60_000;
const RENEW_STEP: u32 = 3;
const RENEW_POLL: Duration = Duration::from_millis(100);
const LANE_REFUSED_CODE: i32 = 66;
const LANE_REFUSED: &str = "iroh_admitted_lane_supports_ping_pty_and_bulk_only";
/// A lease holds one PTY session, so a second open has to say so plainly.
const LEASE_BUSY: (i32, &str) = (66, "iroh_lease_session_conflict");
const SUBJECT_REFUSED_CODE: i32 = 43;
const SUBJECT_REFUSED: &str = "iroh_subject_denied";

fn utc_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Handshake {
    Admit {
        grant: admission::SignedGrant,
    },
    Renew {
        grant: admission::SignedGrant,
    },
    BulkUploadV1 {
        transfer_id: String,
        policy: UploadPolicy,
    },
}

#[derive(Deserialize, Serialize)]
struct UploadAgreement {
    kind: String,
    transfer_id: String,
    policy: UploadPolicy,
}

const BULK_UPLOAD_V1: &str = "rdog.bulk-upload.v1";

struct UploadAdmission {
    transfer_id: String,
    policy: UploadPolicy,
    opened: bool,
}

impl UploadAdmission {
    fn allows(
        &self,
        verb: Option<&crate::control_core::FileTransferVerb<'_>>,
        id: Option<&str>,
    ) -> bool {
        use crate::control_core::FileTransferVerb;
        id == Some(self.transfer_id.as_str())
            && match verb {
                Some(FileTransferVerb::PutFile(_)) => !self.opened,
                Some(FileTransferVerb::Chunk(_) | FileTransferVerb::End(_)) => self.opened,
                _ => false,
            }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum HandshakeReply {
    Admitted,
    Renewed,
    Refused { code: u32, reason: String },
}

fn handshake_reply(reply: &HandshakeReply) -> io::Result<String> {
    serde_json::to_string(reply).map_err(io::Error::other)
}

fn refuse_frame(
    transport: &mut ControlTransport,
    request_id: Option<u64>,
    code: i32,
    reason: &str,
) -> io::Result<()> {
    let line = crate::control_core::render_protocol_error_response(request_id, code, reason);
    transport.write_message(&line)
}

/// Whether the local policy file names this party, asked without a session.
fn identity_admitted(
    admission: &Option<Arc<Mutex<admission::Admission>>>,
    peer: EndpointId,
) -> bool {
    let Some(state) = admission else {
        return false;
    };
    match state.lock() {
        Ok(state) => state.party_permitted(peer),
        Err(_) => false,
    }
}

fn require_active(
    admission: &Arc<Mutex<admission::Admission>>,
    peer: EndpointId,
    lease: &str,
) -> admission::AdmissionResult<()> {
    admission
        .lock()
        .map_err(|_| admission::Rejection::Denied)?
        .active(peer, lease, utc_ms())
}

fn serve_admitted(
    mut transport: ControlTransport,
    peer: EndpointId,
    path: &'static str,
    admission: Arc<Mutex<admission::Admission>>,
    sampler: &PathSampler,
    gate: &mut BulkPathGate,
    tracking: Option<(Arc<roaming::LongLanes>, Arc<Connection>)>,
) -> io::Result<()> {
    let mut evidence = DaemonPathEvidence::new(gate.capability);
    transport.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    log::info!("iroh admitted lane reading the handshake");
    let Some(first) = transport.read_message()? else {
        log::info!("iroh admitted lane saw end of stream before a handshake");
        return Ok(());
    };
    log::info!("iroh admitted lane handshake bytes={}", first.len());
    let Ok(Handshake::Admit { grant }) = serde_json::from_str::<Handshake>(&first) else {
        // The admitted lane keeps answering the P1 ping one-shot, so the formal
        // CLI's diagnostic path needs no handshake; anything else is refused.
        // The local policy stays the authority: a revoked peer gets no ping.
        if !ping_policy_allows(&admission, peer) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("iroh ping refused by the local policy: peer={peer}"),
            ));
        }
        // bulk 要过租约 (`require_active`) 与路径门禁, 所以这里只认 ping ——
        // 未握手的首行若放 bulk 进来, 等于绕开租约。
        if let Ok(request) = ping_request(&first) {
            let outcome = execute_ping(request.request_id, "");
            ControlPeerSession::new("iroh-admitted").dispatch_outcome(outcome, &mut transport)?;
            return transport.close();
        }
        let refusal = admission::Rejection::Denied.code_reason();
        let reply = HandshakeReply::Refused {
            code: refusal.0,
            reason: refusal.1.to_owned(),
        };
        transport.write_message(&handshake_reply(&reply)?)?;
        log::info!("iroh handshake requires admit or ping first");
        return transport.close();
    };
    let lease = grant.claims.session.clone();
    let owner = match admission
        .lock()
        .map_err(|_| io::Error::other("admission lock poisoned"))?
        .admit(peer, &grant, utc_ms())
    {
        Ok(()) => {
            let owner = TransferOwner::iroh(peer, &lease);
            transport.write_message(&handshake_reply(&HandshakeReply::Admitted)?)?;
            owner
        }
        Err(rejection) => {
            let (code, reason) = rejection.code_reason();
            let reply = HandshakeReply::Refused {
                code,
                reason: reason.to_owned(),
            };
            transport.write_message(&handshake_reply(&reply)?)?;
            log::info!("iroh session refused peer={peer} path={path} reason={reason}");
            return transport.close();
        }
    };
    transport.set_read_timeout(None)?;
    log::info!("iroh session admitted peer={peer} path={path}");
    evidence.protection = tracking.map(|(lanes, connection)| {
        roaming::LaneProtection::new(lanes, connection, admission.clone(), lease.clone())
    });
    let _owner_lease = OwnerLease::new(owner.clone());
    let result = serve_lane(
        &mut transport,
        peer,
        &lease,
        &admission,
        sampler,
        gate,
        &mut evidence,
        &owner,
        &owner,
    );
    if let PathSampler::Lane { conn, .. } = sampler {
        log_lane_closed(conn, &lease);
    }
    result.and(transport.close())
}

/// The lane transport as the PTY bridge sees it.
///
/// The bridge owns the stream for the whole session, so the frames that are not
/// PTY input have to be handled here: a renewal typed into the remote program
/// never renews anything, and a close that names a foreign session must not end
/// this one.
struct LaneIo<'a> {
    transport: &'a mut ControlTransport,
    admission: &'a Arc<Mutex<admission::Admission>>,
    peer: EndpointId,
    subject: &'a str,
    session: &'a str,
}

impl crate::shell::PtyBridgeIo for LaneIo<'_> {
    fn read_message(&mut self) -> io::Result<Option<String>> {
        loop {
            let Some(message) = self.transport.read_message()? else {
                return Ok(None);
            };
            if message.starts_with('{') {
                match serde_json::from_str::<Handshake>(&message) {
                    Ok(Handshake::Renew { grant }) => {
                        let renewed = self
                            .admission
                            .lock()
                            .map_err(|_| io::Error::other("admission lock poisoned"))?
                            .renew(self.peer, &grant, utc_ms());
                        match renewed {
                            Ok(()) => log::info!("iroh lease renewed"),
                            Err(rejection) => {
                                let (code, reason) = rejection.code_reason();
                                log::info!(
                                    "iroh lease renewal refused code={code} reason={reason}"
                                );
                            }
                        }
                        continue;
                    }
                    Ok(_) => {
                        log::info!("iroh admitted lane refused a handshake inside a session");
                        continue;
                    }
                    Err(_) => {}
                }
            }
            if let Some(session_id) = lane_target(&message) {
                if session_id != self.session {
                    // A close for any other session is not this session's input,
                    // and the bridge matches only its own id.
                    log::info!(
                        "iroh lifecycle frame refused: session={session_id} is not this lane's"
                    );
                    continue;
                }
                if !matches!(
                    crate::pty_control::authorize_pty_subject(&session_id, self.subject)?,
                    crate::pty_control::SubjectAccess::Allowed
                ) {
                    log::info!("iroh close refused: foreign session={session_id}");
                    continue;
                }
            }
            return Ok(Some(message));
        }
    }

    fn write_message(&mut self, message: &str) -> io::Result<()> {
        self.transport.write_message(message).map_err(|err| {
            // Any write failure leaves a possibly partial frame behind, which the
            // guard has already made permanent for this stream.
            match err.kind() {
                io::ErrorKind::InvalidData => err,
                _ => io::Error::other(format!("{FRAME_BROKEN}: {err}")),
            }
        })
    }
}

impl crate::shell::PtyBridgeTransport for LaneIo<'_> {
    fn set_bridge_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.transport.set_read_timeout(timeout)
    }
}

/// A frame stream that lost part of a frame cannot carry anything else, so the
/// session ends with that reason instead of being left half open.
fn abort_broken_frame(session: &str, err: &io::Error) -> io::Result<()> {
    if !err.to_string().contains(FRAME_BROKEN) {
        return Ok(());
    }
    log::info!("iroh lane aborted reason={FRAME_BROKEN} session={session}");
    crate::pty_control::close_pty_session_with_reason(session, FRAME_BROKEN)?;
    Ok(())
}

fn lane_target(message: &str) -> Option<String> {
    // Anything that is not a lifecycle command for one session, a resize frame
    // included, has to fall through to the bridge untouched.
    match parse_control_line(message) {
        Ok(ControlParseResult::Control(ControlRequest {
            command: ControlCommand::PtyClose(request),
            ..
        })) => Some(request.session_id),
        Ok(ControlParseResult::Control(ControlRequest {
            command: ControlCommand::PtyDetach(request),
            ..
        })) => Some(request.session_id),
        _ => None,
    }
}

fn serve_lane(
    transport: &mut ControlTransport,
    peer: EndpointId,
    lease: &str,
    admission: &Arc<Mutex<admission::Admission>>,
    sampler: &PathSampler,
    gate: &mut BulkPathGate,
    evidence: &mut DaemonPathEvidence,
    owner: &TransferOwner,
    holder: &TransferOwner,
) -> io::Result<()> {
    let subject = peer.to_string();
    let mut upload: Option<UploadAdmission> = None;
    loop {
        let Some(line) = transport.read_message()? else {
            // 对端把写半边关了。debug 级: 正常收尾也会走到这里, 默认输出里不该多一行。
            log::debug!("iroh lane saw end of stream");
            return Ok(());
        };
        // 逐行的 verb 与字节数是排障面 (卡在首块时"收没收到"靠它), 但不该进默认输出。
        log::debug!(
            "iroh lane line bytes={} verb={}",
            line.len(),
            line.split_once(':')
                .map(|(verb, _)| verb)
                .unwrap_or(line.as_str())
        );
        if line.starts_with('{') {
            match serde_json::from_str::<Handshake>(&line) {
                Ok(Handshake::Renew { grant }) => {
                    // Renewal is one-way: the client keeps its session by
                    // renewing, and a refused renewal shows up as the lease
                    // running out rather than as a frame in the PTY stream.
                    match admission
                        .lock()
                        .map_err(|_| io::Error::other("admission lock poisoned"))?
                        .renew(peer, &grant, utc_ms())
                    {
                        Ok(()) => {}
                        Err(rejection) => {
                            let (code, reason) = rejection.code_reason();
                            log::info!("iroh lease renewal refused code={code} reason={reason}");
                        }
                    }
                }
                Ok(Handshake::BulkUploadV1 {
                    transfer_id,
                    policy,
                }) if upload.is_none() && !transfer_id.is_empty() && transfer_id.len() <= 256 => {
                    let effective = admission
                        .lock()
                        .map_err(|_| io::Error::other("admission lock poisoned"))?
                        .upload_policy(peer, lease, utc_ms(), policy);
                    match effective {
                        Ok(policy) => {
                            let reply = serde_json::to_string(&UploadAgreement {
                                kind: BULK_UPLOAD_V1.to_owned(),
                                transfer_id: transfer_id.clone(),
                                policy,
                            })
                            .map_err(io::Error::other)?;
                            upload = Some(UploadAdmission {
                                transfer_id,
                                policy,
                                opened: false,
                            });
                            transport.write_message(&format!("@response {reply}"))?;
                        }
                        Err(rejection) => {
                            let (code, reason) = rejection.code_reason();
                            refuse_frame(transport, None, code as i32, reason)?;
                        }
                    }
                }
                _ => {
                    refuse_frame(transport, None, LANE_REFUSED_CODE, LANE_REFUSED)?;
                }
            }
            continue;
        }

        if let Some(request) = crate::pty_control::parse_pty_open_request(&line)? {
            if let Err(rejection) = require_active(admission, peer, lease) {
                let (code, reason) = rejection.code_reason();
                refuse_frame(transport, None, code as i32, reason)?;
                continue;
            }
            // A lease holds one session: a detached session stays alive, and a
            // second open on the same lease would put it beyond every reclaim.
            let held = admission
                .lock()
                .map_err(|_| io::Error::other("admission lock poisoned"))?
                .session_of(lease);
            if let Some(held) = held.filter(|held| crate::pty_control::pty_session_registered(held))
            {
                log::info!("iroh pty refused: lease already holds session={held}");
                let (code, reason) = LEASE_BUSY;
                refuse_frame(transport, None, code, reason)?;
                continue;
            }
            let _serving = evidence.track(false)?;
            let mut session = match crate::pty_control::open_attached_pty_session(request) {
                Ok(session) => session,
                Err(err) => {
                    refuse_frame(transport, None, 64, &err.to_string())?;
                    continue;
                }
            };
            let pty = session.session_id().to_owned();
            crate::pty_control::bind_pty_session_subject(&pty, &subject)?;
            admission
                .lock()
                .map_err(|_| io::Error::other("admission lock poisoned"))?
                .record_session(lease, pty.clone());
            log::info!("iroh pty opened session={pty} lease={lease}");
            let mut lane = LaneIo {
                transport,
                admission,
                peer,
                subject: &subject,
                session: &pty,
            };
            if let Err(err) = crate::shell::bridge_attached_pty_session(&mut lane, &mut session) {
                abort_broken_frame(&pty, &err)?;
                return Err(err);
            }
            continue;
        }

        if let Some(request) = crate::pty_control::parse_pty_attach_request(&line)? {
            if let Err(rejection) = require_active(admission, peer, lease) {
                let (code, reason) = rejection.code_reason();
                refuse_frame(transport, None, code as i32, reason)?;
                continue;
            }
            match crate::pty_control::authorize_pty_subject(&request.session_id, &subject)? {
                crate::pty_control::SubjectAccess::Allowed => {}
                crate::pty_control::SubjectAccess::Foreign => {
                    refuse_frame(transport, None, SUBJECT_REFUSED_CODE, SUBJECT_REFUSED)?;
                    continue;
                }
                crate::pty_control::SubjectAccess::Missing => {
                    refuse_frame(transport, None, 64, "PTY session not found")?;
                    continue;
                }
            }
            // A lease holds one session, and the runtime marks a PTY attached the
            // moment it is claimed. Both checks therefore have to run before the
            // claim, or a refusal would strand the target as attached to a stream
            // that is already gone.
            let held = admission
                .lock()
                .map_err(|_| io::Error::other("admission lock poisoned"))?
                .session_of(lease);
            if let Some(held) = held.filter(|held| {
                *held != request.session_id && crate::pty_control::pty_session_registered(held)
            }) {
                log::info!("iroh pty attach refused: lease already holds session={held}");
                let (code, reason) = LEASE_BUSY;
                refuse_frame(transport, None, code, reason)?;
                continue;
            }
            let _serving = evidence.track(false)?;
            let Some(mut session) = crate::pty_control::attach_active_pty_session(request)? else {
                refuse_frame(transport, None, 64, "PTY session not found")?;
                continue;
            };
            let attached = session.session_id().to_owned();
            if let Err(rejection) = admission
                .lock()
                .map_err(|_| io::Error::other("admission lock poisoned"))?
                .attach_session(lease, &attached, crate::pty_control::pty_session_registered)
            {
                // Belt and braces: the claim above already marked the session as
                // attached. Release it as a detach, not a disconnect — the target
                // belongs to another lease, so it must survive this refusal.
                let _ = session.detach("attach_refused");
                let (code, reason) = rejection.code_reason();
                refuse_frame(transport, None, code as i32, reason)?;
                continue;
            }
            log::info!("iroh pty reattached session={attached}");
            let mut lane = LaneIo {
                transport,
                admission,
                peer,
                subject: &subject,
                session: &attached,
            };
            if let Err(err) = crate::shell::bridge_attached_pty_session(&mut lane, &mut session) {
                abort_broken_frame(&attached, &err)?;
                return Err(err);
            }
            continue;
        }

        let request = match parse_control_line(&line) {
            Ok(ControlParseResult::Control(request)) => request,
            _ => {
                refuse_frame(transport, None, LANE_REFUSED_CODE, LANE_REFUSED)?;
                continue;
            }
        };
        match request.command {
            ControlCommand::Ping => {
                let outcome = execute_ping(request.request_id, "");
                ControlPeerSession::new("iroh-admitted").dispatch_outcome(outcome, transport)?;
            }
            ControlCommand::PtyClose(close) => {
                if let Err(rejection) = require_active(admission, peer, lease) {
                    let (code, reason) = rejection.code_reason();
                    refuse_frame(transport, request.request_id, code as i32, reason)?;
                    continue;
                }
                match crate::pty_control::authorize_pty_subject(&close.session_id, &subject)? {
                    crate::pty_control::SubjectAccess::Allowed => {
                        let closed = crate::pty_control::close_pty_session_with_reason(
                            &close.session_id,
                            "force_close",
                        )?;
                        if closed {
                            let line = crate::control_core::render_control_response_payload(
                                request.request_id,
                                0,
                                b"",
                                b"",
                            );
                            transport.write_message(&line)?;
                        } else {
                            refuse_frame(transport, None, 64, "PTY session not found")?;
                        }
                    }
                    crate::pty_control::SubjectAccess::Foreign => {
                        refuse_frame(
                            transport,
                            request.request_id,
                            SUBJECT_REFUSED_CODE,
                            SUBJECT_REFUSED,
                        )?;
                    }
                    crate::pty_control::SubjectAccess::Missing => {
                        refuse_frame(transport, request.request_id, 64, "PTY session not found")?;
                    }
                }
            }
            ControlCommand::PtyDetach(detach) => {
                if let Err(rejection) = require_active(admission, peer, lease) {
                    let (code, reason) = rejection.code_reason();
                    refuse_frame(transport, request.request_id, code as i32, reason)?;
                    continue;
                }
                match crate::pty_control::authorize_pty_subject(&detach.session_id, &subject)? {
                    crate::pty_control::SubjectAccess::Allowed => {
                        match crate::pty_control::detach_active_pty_session(&detach.session_id) {
                            Ok(true) => {
                                let line = crate::control_core::render_control_response_payload(
                                    request.request_id,
                                    0,
                                    b"",
                                    b"",
                                );
                                transport.write_message(&line)?;
                            }
                            Ok(false) => refuse_frame(
                                transport,
                                request.request_id,
                                64,
                                "PTY session not found",
                            )?,
                            Err(err) => {
                                refuse_frame(transport, request.request_id, 64, &err.to_string())?
                            }
                        }
                    }
                    crate::pty_control::SubjectAccess::Foreign => {
                        refuse_frame(
                            transport,
                            request.request_id,
                            SUBJECT_REFUSED_CODE,
                            SUBJECT_REFUSED,
                        )?;
                    }
                    crate::pty_control::SubjectAccess::Missing => {
                        refuse_frame(transport, request.request_id, 64, "PTY session not found")?;
                    }
                }
            }
            other if crate::control_core::is_file_transfer_command(&other) => {
                let active = if let Some(upload) = upload.as_mut() {
                    admission
                        .lock()
                        .map_err(|_| io::Error::other("admission lock poisoned"))?
                        .upload_policy(peer, lease, utc_ms(), upload.policy)
                        .map(|policy| upload.policy = policy)
                } else {
                    require_active(admission, peer, lease)
                };
                if let Err(rejection) = active {
                    let (code, reason) = rejection.code_reason();
                    refuse_frame(transport, request.request_id, code as i32, reason)?;
                    continue;
                }
                serve_bulk_request(
                    transport,
                    request.request_id,
                    &other,
                    sampler,
                    gate,
                    evidence,
                    upload.as_mut(),
                    owner,
                    holder,
                )?;
            }
            _ => refuse_frame(transport, None, LANE_REFUSED_CODE, LANE_REFUSED)?,
        }
    }
}

async fn lease_sweeper(admission: Arc<Mutex<admission::Admission>>) {
    loop {
        tokio::time::sleep(LEASE_TICK).await;
        let work = match admission.lock() {
            Ok(mut state) => state.sweep(utc_ms(), crate::pty_control::pty_session_registered),
            Err(_) => return,
        };
        for termination in work {
            log::info!(
                "iroh lease reclaim session={} reason={}",
                termination.pty,
                termination.reason
            );
            let _ = crate::pty_control::close_pty_session_with_reason(
                &termination.pty,
                termination.reason,
            );
        }
    }
}

fn connect_route(
    data: &Endpoint,
    addr: &EndpointAddr,
    path: Route,
    relay: &Relay,
    routable: bool,
) -> Result<EndpointAddr> {
    let addrs = match path {
        Route::Direct | Route::Auto => {
            let candidates = addr
                .ip_addrs()
                .map(|ip| network(*ip, routable).map(TransportAddr::Ip))
                .collect::<Result<Vec<_>>>()?;
            if candidates.is_empty() {
                return Err("no iroh direct candidate".into());
            }
            candidates
        }
        Route::Relay if addr.relay_urls().any(|url| *url == relay.url) => {
            vec![TransportAddr::Relay(relay.url.clone())]
        }
        Route::Relay => return Err("iroh directory has no configured relay candidate".into()),
    };
    Ok(EndpointAddr::from_parts(addr.id, addrs))
}

async fn connect_once(
    data: &Endpoint,
    addr: &EndpointAddr,
    candidate: Route,
    relay: &Relay,
    routable: bool,
    direct_budget: Duration,
) -> Result<(Connection, Route)> {
    let target = connect_route(data, addr, candidate, relay, routable)?;
    let budget = match candidate {
        Route::Relay => RELAY_CONNECT,
        Route::Direct | Route::Auto => direct_budget,
    };
    let conn = timeout(budget, data.connect(target, CONTROL_ALPN)).await??;
    let actual = await_route(&conn, routable).await?;
    Ok((conn, actual))
}

async fn candidate_endpoint(
    key: &SecretKey,
    bind: Option<SocketAddr>,
    candidate: Route,
    relay: &Relay,
    routable: bool,
) -> Result<Endpoint> {
    match candidate {
        Route::Direct => {
            endpoint_with_network(key.clone(), bind, CONTROL_ALPN, None, routable).await
        }
        Route::Relay | Route::Auto => {
            endpoint_with_network(key.clone(), None, CONTROL_ALPN, Some(relay), routable).await
        }
    }
}

async fn connect_with_path(
    key: &SecretKey,
    bind: Option<SocketAddr>,
    addr: &EndpointAddr,
    cfg: &ClientConfig,
    direct_budget: Duration,
    exclusive_relay: bool,
) -> Result<(Endpoint, Connection, Route, Option<RelayClientLock>)> {
    let candidates = match cfg.path()? {
        Route::Auto => vec![Route::Direct, Route::Relay],
        single => vec![single],
    };
    let mut last: Option<Box<dyn std::error::Error + Send + Sync>> = None;
    for candidate in candidates {
        let relay_lock = if candidate == Route::Relay {
            Some(relay_client_lock(key, &cfg.relay.url, exclusive_relay)?)
        } else {
            None
        };
        // Each candidate gets the endpoint its own profile would use: a remote
        // that a stalled attempt already knows keeps retrying that path, so the
        // relay retry has to start from a fresh relay-only endpoint.
        let data = candidate_endpoint(key, bind, candidate, &cfg.relay, cfg.routable).await?;
        match connect_once(
            &data,
            addr,
            candidate,
            &cfg.relay,
            cfg.routable,
            direct_budget,
        )
        .await
        {
            Ok((conn, actual)) if actual == candidate => {
                return Ok((data, conn, actual, relay_lock))
            }
            Ok(_) => {
                data.close().await;
                return Err("iroh connection selected a prohibited route".into());
            }
            Err(err) => {
                log::info!("iroh_path={} unavailable: {err}", candidate.label());
                data.close().await;
                last = Some(err);
            }
        }
    }
    Err(last.unwrap_or_else(|| "iroh has no reachable path".into()))
}

/// 上传的数据连接: 前向直连 → (直连不可得时) 反向探针给出的地址 → relay (`auto` 才允许)。
///
/// 前两步都只产出 `direct`; 反向给地址这件事**不**放宽任何授权 —— 数据连接仍要过对端的准入
/// lane 与租约, `direct_only` / 显式 `direct` 也仍不允许由 relay 承载。
/// 一次上传数据连接的拨号结果。`hold` 是必须活到 lane 结束的旁路连接 (反向探针那两条):
/// 它们撑开的映射就是这次数据连接的凭据, 提前关掉等于把凭据收回去。
struct UploadDial {
    endpoint: Endpoint,
    conn: Connection,
    route: Route,
    relay_lock: Option<RelayClientLock>,
    source: AddressSource,
    hold: Vec<Connection>,
    /// 反向探针的 relay 独占锁: 与 `hold` 里那两条连接同寿, 关在 lane 收尾时。
    probe_lock: Option<RelayClientLock>,
}

async fn connect_upload(
    key: &SecretKey,
    bind: Option<SocketAddr>,
    addr: &EndpointAddr,
    cfg: &ClientConfig,
    direct_budget: Duration,
    upload_auto: bool,
) -> Result<UploadDial> {
    let mut notes: Vec<String> = Vec::new();
    let forward = candidate_endpoint(key, bind, Route::Direct, &cfg.relay, cfg.routable).await?;
    match connect_once(
        &forward,
        addr,
        Route::Direct,
        &cfg.relay,
        cfg.routable,
        direct_budget,
    )
    .await
    {
        Ok((conn, Route::Direct)) => {
            return Ok(UploadDial {
                endpoint: forward,
                conn,
                route: Route::Direct,
                relay_lock: None,
                source: AddressSource::Forward,
                hold: Vec::new(),
                probe_lock: None,
            })
        }
        Ok((_, actual)) => {
            forward.close().await;
            return Err(format!(
                "iroh connection selected a prohibited route: {}",
                actual.label()
            )
            .into());
        }
        Err(err) => {
            log::info!("iroh_path=direct unavailable: {err}");
            forward.close().await;
            notes.push(format!("forward: {err}"));
        }
    }
    match reverse_direct_address(key, bind, addr, cfg, CONNECT).await {
        Ok(probe) => {
            let target = EndpointAddr::from_parts(addr.id, [TransportAddr::Ip(probe.addr)]);
            let dialed = connect_once(
                &probe.endpoint,
                &target,
                Route::Direct,
                &cfg.relay,
                cfg.routable,
                direct_budget,
            )
            .await;
            match dialed {
                Ok((conn, Route::Direct)) => {
                    log::info!(
                        "iroh_path=direct address_source={} addr={}",
                        probe.source.as_str(),
                        probe.addr
                    );
                    let ProbeDirectAddress {
                        endpoint,
                        hold,
                        _probe_lock,
                        source,
                        ..
                    } = probe;
                    return Ok(UploadDial {
                        endpoint,
                        conn,
                        route: Route::Direct,
                        relay_lock: None,
                        source,
                        hold,
                        probe_lock: Some(_probe_lock),
                    });
                }
                Ok((_, actual)) => notes.push(format!(
                    "{} address dialed {}",
                    probe.source.as_str(),
                    actual.label()
                )),
                Err(err) => {
                    log::info!(
                        "iroh_path=probe address unavailable source={}: {err}",
                        probe.source.as_str()
                    );
                    notes.push(format!("{} address: {err}", probe.source.as_str()));
                }
            }
            probe.close().await;
        }
        Err(err) => {
            log::info!("iroh probe unavailable: {err}");
            notes.push(format!("probe: {err}"));
        }
    }
    if !upload_auto {
        return Err(format!("iroh has no reachable path ({})", notes.join("; ")).into());
    }
    let relay_lock = Some(relay_client_lock(key, &cfg.relay.url, upload_auto)?);
    let data = candidate_endpoint(key, bind, Route::Relay, &cfg.relay, cfg.routable).await?;
    match connect_once(
        &data,
        addr,
        Route::Relay,
        &cfg.relay,
        cfg.routable,
        direct_budget,
    )
    .await
    {
        Ok((conn, Route::Relay)) => {
            return Ok(UploadDial {
                endpoint: data,
                conn,
                route: Route::Relay,
                relay_lock,
                source: AddressSource::Relay,
                hold: Vec::new(),
                probe_lock: None,
            })
        }
        Ok((_, actual)) => {
            data.close().await;
            notes.push(format!("relay dialed {}", actual.label()));
        }
        Err(err) => {
            data.close().await;
            notes.push(format!("relay: {err}"));
        }
    }
    Err(format!("iroh has no reachable path ({})", notes.join("; ")).into())
}

/// 一次探针给出的对端直连地址 (RAI-1205)。
///
/// `hold` 必须活到数据连接用完: 反向链路由接收端发起, 它撑开的那条 NAT 映射在连接断掉之后
/// 就没了 —— 先关它再拨号, 等于把刚拿到的地址扔掉。数据连接也从**同一个 endpoint** 发出,
/// 源端口因此和撑开映射的那条连接一致。
struct ProbeDirectAddress {
    endpoint: Endpoint,
    /// 必须活到数据连接建立为止的连接: 反向那条撑开接收端的映射, 前向那条是回拨存在的前提。
    hold: Vec<Connection>,
    /// 探针 endpoint 挂在 relay 上收消息, 与一条数据 relay lane 是同一种接收端: 同 identity 会互相
    /// 顶替, 所以锁必须跟着连接活到用完, 不能只锁拨号那一下 (评审: 与既有所有 relay 接收路径同口径)。
    _probe_lock: RelayClientLock,
    source: AddressSource,
    addr: SocketAddr,
}

impl ProbeDirectAddress {
    async fn close(self) {
        for conn in &self.hold {
            conn.close(0u32.into(), b"probe done");
        }
        self.endpoint.close().await;
    }
}

/// 在**回拨连接上**确认三件事, 才交出对端地址:
///
/// 1. 预期身份 —— 由 `accept_direct_probe_reverse` 核 (endpoint id + `DIRECT_PROBE_RETURN_ALPN`);
/// 2. 匹配本次请求的获准回应 —— `@ping#<本次请求号>` 的 `pong` 且 id 一致 (错号、无回执、被拒
///    都不许选中);
/// 3. 直连 —— 回执之后仍是直连, 地址取自那一刻。
async fn reverse_probe_address(
    data: &Endpoint,
    peer: EndpointId,
    cfg: &ClientConfig,
    budget: Duration,
    request_id: u64,
) -> Result<(Connection, SocketAddr)> {
    let conn = timeout(budget, accept_direct_probe_reverse(data, peer)).await??;
    let line = format!("@ping#{request_id}");
    exchange_ping(&conn, cfg, &line, Some(request_id)).await?;
    await_direct(&conn, cfg.routable, budget).await?;
    let (addr, _) = selected_direct_path(&conn, cfg.routable)
        .ok_or("iroh reverse probe lost its direct path after the reply")?;
    Ok((conn, addr))
}

/// 前向直连拿不到地址时, 请接收端回拨一次, 用**回拨连接上核过的那个地址**去拨数据连接
/// (rustdog#225)。
///
/// 这里只有一条探测有资格提供地址 —— 反向那条。前向拨号 (请求方 → 接收端, 经 relay) 仍然要发,
/// 但它的用途只是**触发接收端回拨**, 它自己观察到的地址不参与选路: 否则"这次用的到底是哪条探测
/// 给的地址"就会被一次巧合的直连收敛改写, 回执里那一格也就不再承重。
///
/// 前向连接必须活到最后: 关掉它, 接收端那边"回答一行"的任务就结束, 回拨连接连同它撑开的映射
/// 一起没了。两个方向都没有直连时如实失败, 不拿 relay 上的读数冒充直连。
async fn reverse_direct_address(
    key: &SecretKey,
    bind: Option<SocketAddr>,
    addr: &EndpointAddr,
    cfg: &ClientConfig,
    budget: Duration,
) -> Result<ProbeDirectAddress> {
    if !addr.relay_urls().any(|url| *url == cfg.relay.url) {
        return Err("iroh directory has no configured relay candidate".into());
    }
    // 这条探针连接挂在 relay 上**收**消息: 它和一条数据 relay lane 是同一种接收端, 同 identity 会
    // 互相顶替 —— 所以它与预热/数据 relay lane 一样, 从拨号前到 endpoint 关闭都持独占锁。两边都是
    // 独占, 所以已经有同 identity 的 relay lane 在跑时, 这里按 `iroh_relay_identity_busy` 如实失败,
    // 不会去把别人的 lane 顶掉。
    let probe_lock = relay_client_lock(key, &cfg.relay.url, true)?;
    let data = endpoint_with_network(
        key.clone(),
        bind,
        DIRECT_PROBE_RETURN_ALPN,
        Some(&cfg.relay),
        cfg.routable,
    )
    .await?;
    let request_id = next_probe_request_id();
    let target = EndpointAddr::from_parts(addr.id, [TransportAddr::Relay(cfg.relay.url.clone())]);
    let forward = match timeout(RELAY_CONNECT, data.connect(target, DIRECT_PROBE_ALPN)).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            data.close().await;
            return Err(format!("iroh reverse probe trigger failed: {err}").into());
        }
        Err(_) => {
            data.close().await;
            return Err("iroh reverse probe trigger timed out".into());
        }
    };
    let reversed = reverse_probe_address(&data, addr.id, cfg, budget, request_id).await;
    match reversed {
        Ok((conn, addr)) => Ok(ProbeDirectAddress {
            endpoint: data,
            hold: vec![forward, conn],
            _probe_lock: probe_lock,
            source: AddressSource::Reverse,
            addr,
        }),
        Err(err) => {
            data.close().await;
            Err(format!("iroh reverse probe unavailable: {err}").into())
        }
    }
}

fn selected_direct_path(
    conn: &Connection,
    routable: bool,
) -> Option<(SocketAddr, LocalTransportAddr)> {
    conn.paths()
        .iter()
        .find_map(|path| match path.remote_addr() {
            TransportAddr::Ip(ip) if path.is_selected() && candidate_ok(*ip, routable).is_ok() => {
                Some((*ip, path.local_addr().clone()))
            }
            _ => None,
        })
}

async fn await_direct(conn: &Connection, routable: bool, budget: Duration) -> Result<SocketAddr> {
    timeout(budget, async {
        loop {
            if let Some((ip, _)) = selected_direct_path(conn, routable) {
                return Ok(ip);
            }
            tokio::select! {
                reason = conn.closed() => return Err(format!("iroh direct probe closed: {reason}").into()),
                _ = tokio::time::sleep(PATH_SAMPLE_STEP) => {}
            }
        }
    })
    .await
    .map_err(|_| "iroh direct probe did not select a direct path")?
}

fn ping_policy_allows(policy: &Mutex<admission::Admission>, peer: EndpointId) -> bool {
    policy.lock().is_ok_and(|policy| policy.admits_ping(peer))
}

struct DirectProbeGate {
    allow: Arc<Vec<EndpointId>>,
    admission: Option<Arc<Mutex<admission::Admission>>>,
    expires: Arc<Mutex<Instant>>,
    slots: Semaphore,
}

impl DirectProbeGate {
    fn allows(&self, peer: EndpointId) -> bool {
        self.expires
            .lock()
            .is_ok_and(|expires| *expires > Instant::now())
            && match &self.admission {
                Some(policy) => ping_policy_allows(policy, peer),
                None => self.allow.contains(&peer),
            }
    }
}

async fn with_probe_reverse<T, R>(
    probe: impl Future<Output = T>,
    reverse: impl Future<Output = R>,
) -> T {
    tokio::pin!(probe);
    tokio::select! {
        reply = &mut probe => reply,
        _reverse = reverse => probe.await,
    }
}

async fn serve_direct_probe(
    conn: &Connection,
    gate: &Arc<DirectProbeGate>,
    routable: bool,
    frame_timeout: Duration,
    reverse: impl Future<Output = Option<Connection>>,
) -> Result<()> {
    let peer = conn.remote_id();
    if !gate.allows(peer) {
        conn.close(DENIED_CODE.into(), DENIED.as_bytes());
        return Ok(());
    }
    let Ok(_slot) = gate.slots.try_acquire() else {
        conn.close(DIRECT_PROBE_BUSY_CODE.into(), b"iroh_direct_probe_busy");
        return Ok(());
    };
    let ping = async {
        let deadline = tokio::time::Instant::now() + MAX_DIRECT_CONNECT + IO;
        let (send, read) = tokio::time::timeout_at(deadline, conn.accept_bi()).await??;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let direct_addr = await_direct(conn, routable, remaining).await?;
        log::info!("iroh direct probe accepted peer={peer} direct_addr={direct_addr}");
        let transport = ControlTransport::Iroh(IrohLineTransport::new(send, read, frame_timeout));
        let check_conn = conn.clone();
        let gate = gate.clone();
        tokio::task::spawn_blocking(move || {
            serve_ping(transport, "direct", || {
                if gate.allows(peer) {
                    Ok(())
                } else {
                    check_conn.close(DENIED_CODE.into(), DENIED.as_bytes());
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, DENIED))
                }
            })
        })
        .await??;
        let _ = timeout(IO, conn.closed()).await;
        Ok(())
    };
    with_probe_reverse(ping, reverse).await
}

async fn dial_direct_probe_reverse<E: std::fmt::Display>(
    forward: &Connection,
    budget: Duration,
    dial: impl Future<Output = std::result::Result<Connection, E>>,
) -> Option<Connection> {
    let peer = forward.remote_id();
    let lane = forward.stable_id();
    log::info!(
        "iroh direct probe reverse dial peer={peer} lane={lane} at_ms={}",
        utc_ms()
    );
    match timeout(budget, dial).await {
        Ok(Ok(conn)) => {
            log::info!(
                "iroh direct probe reverse connected peer={peer} lane={lane} at_ms={}",
                utc_ms()
            );
            Some(conn)
        }
        Ok(Err(err)) => {
            log::info!("iroh direct probe reverse unavailable peer={peer} lane={lane}: {err}");
            None
        }
        Err(_) => {
            log::info!(
                "iroh direct probe reverse unavailable peer={peer} lane={lane}: deadline elapsed"
            );
            None
        }
    }
}

async fn accept_direct_probe_reverse(data: &Endpoint, peer: EndpointId) -> Result<Connection> {
    loop {
        let incoming = data
            .accept()
            .await
            .ok_or("iroh direct probe endpoint closed")?;
        let Ok(Ok(conn)) = timeout(IO, incoming).await else {
            continue;
        };
        if conn.remote_id() == peer && conn.alpn() == DIRECT_PROBE_RETURN_ALPN {
            log::info!(
                "iroh direct probe reverse accepted peer={peer} at_ms={}",
                utc_ms()
            );
            return Ok(conn);
        }
        conn.close(DENIED_CODE.into(), DENIED.as_bytes());
    }
}

/// 反向探针的请求号: 只用来把回执对回**这一次**探针 (与 bulk 的 `transfer_id` 无关)。
static PROBE_REQUEST_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_probe_request_id() -> u64 {
    PROBE_REQUEST_IDS.fetch_add(1, Ordering::Relaxed)
}

/// 这次上传的直连地址是哪条探测给的 (RAI-1205 / rustdog#225)。
///
/// 它回答的是**地址来源**, 不是路径类别: 前向直连与反向直连的 `path` 都是 `direct`,
/// 两者的区别只有这一格能读出来。`relay` 表示这次上传没有用到任何直连地址。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddressSource {
    /// 前向: 请求方拨向接收端 (目录给出的候选, 或前向探针在直连上观察到的地址)。
    Forward,
    /// 反向: 接收端回拨到原请求方, 原请求方在**那条连接上**核过身份、回执与直连。
    Reverse,
    /// 没有直连地址可用, 由 relay 承载。
    Relay,
}

impl AddressSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::Reverse => "reverse",
            Self::Relay => "relay",
        }
    }
}

/// 回拨连接上只回答一行 `@ping`: 它证明"这个身份回应了这次请求", 不承载 bulk, 也不授予任何
/// 写权限 —— 文件仍走另一条走同一套准入与租约的数据连接。
///
/// 不回话 (旧客户端) 是正常路径: 这条连接的唯一原有用途是撑开接收端的 NAT 映射, 所以读不到
/// 就只记一行, 连接照旧被调用方持有到前向探针结束。
async fn serve_probe_return(
    conn: &Connection,
    gate: &Arc<DirectProbeGate>,
    frame_timeout: Duration,
) -> Result<()> {
    let peer = conn.remote_id();
    let (send, read) = timeout(IO, conn.accept_bi()).await??;
    if !gate.allows(peer) {
        conn.close(DENIED_CODE.into(), DENIED.as_bytes());
        return Ok(());
    }
    let transport = ControlTransport::Iroh(IrohLineTransport::new(send, read, frame_timeout));
    let check = conn.clone();
    let gate = gate.clone();
    tokio::task::spawn_blocking(move || {
        serve_ping(transport, "direct-reverse", || {
            if gate.allows(peer) {
                Ok(())
            } else {
                check.close(DENIED_CODE.into(), DENIED.as_bytes());
                Err(io::Error::new(io::ErrorKind::PermissionDenied, DENIED))
            }
        })
    })
    .await??;
    Ok(())
}

async fn connect_direct_probe(
    data: &Endpoint,
    addr: &EndpointAddr,
    relay: &Relay,
    direct_budget: Duration,
) -> Result<Connection> {
    let target = EndpointAddr::from_parts(addr.id, [TransportAddr::Relay(relay.url.clone())]);
    let peer = addr.id;
    log::info!(
        "iroh direct probe forward dial peer={peer} at_ms={}",
        utc_ms()
    );
    let conn = timeout(RELAY_CONNECT, data.connect(target, DIRECT_PROBE_ALPN))
        .await
        .map_err(|_| "iroh direct probe forward dial timed out")??;
    let connected = Instant::now();
    let initial = await_route(&conn, true).await?;
    log::info!(
        "iroh direct probe initial_path={} wait_ms={}",
        initial.label(),
        direct_budget.as_millis(),
    );
    let addr = await_direct(&conn, true, direct_budget).await?;
    log::info!(
        "iroh direct probe selected direct_addr={addr} switch_ms={}",
        connected.elapsed().as_millis()
    );
    Ok(conn)
}

#[derive(Debug, PartialEq, Eq)]
struct BulkPrewarmTuple {
    peer: EndpointId,
    local: SocketAddr,
    remote: SocketAddr,
}

fn observed_bulk_tuple(
    data: &Endpoint,
    peer: EndpointId,
    remote: SocketAddr,
    local: LocalTransportAddr,
) -> Option<BulkPrewarmTuple> {
    let sockets = data.bound_sockets();
    let [bound] = sockets.as_slice() else {
        return None;
    };
    let local = bulk_local_addr(*bound, local)?;
    Some(BulkPrewarmTuple {
        peer,
        local,
        remote,
    })
}

fn bulk_local_addr(bound: SocketAddr, local: LocalTransportAddr) -> Option<SocketAddr> {
    let LocalTransportAddr::Ip(interface) = local else {
        return None;
    };
    let local_ip = interface
        .map(|ip| ip.to_canonical())
        .or_else(|| (!bound.ip().is_unspecified()).then_some(bound.ip()))?;
    if local_ip.is_unspecified()
        || local_ip.is_ipv4() != bound.is_ipv4()
        || (!bound.ip().is_unspecified() && local_ip != bound.ip())
        || bound.port() == 0
    {
        return None;
    }
    if bound.ip().is_unspecified() {
        if matches!(local_ip, std::net::IpAddr::V6(ip) if ip.is_unicast_link_local()) {
            return None;
        }
        Some(SocketAddr::new(local_ip, bound.port()))
    } else {
        Some(bound)
    }
}

async fn close_direct_probe(data: Endpoint, peer: EndpointId) {
    let closed = data.closed();
    data.close().await;
    closed.await;
    drop(data);
    log::info!("iroh direct probe endpoint closed peer={peer}");
}

async fn direct_ping_probe(
    key: SecretKey,
    bind: SocketAddr,
    addr: &EndpointAddr,
    cfg: &ClientConfig,
    budget: Duration,
    line: &str,
    request_id: Option<u64>,
    publish: impl FnOnce(&PingReply),
) -> Result<(PingReply, Option<BulkPrewarmTuple>)> {
    if !addr.relay_urls().any(|url| *url == cfg.relay.url) {
        return Err("iroh directory has no configured relay candidate".into());
    }
    let data = endpoint_with_network(
        key,
        Some(bind),
        DIRECT_PROBE_RETURN_ALPN,
        Some(&cfg.relay),
        true,
    )
    .await?;
    let probe = async {
        let conn = connect_direct_probe(&data, addr, &cfg.relay, budget).await?;
        if cfg.probe_direct_via_relay {
            log::info!("iroh_path=direct");
        }
        let reply = exchange_ping(&conn, cfg, line, request_id).await?;
        let (remote, local) = selected_direct_path(&conn, cfg.routable)
            .ok_or("iroh direct probe lost its direct path before pong")?;
        let tuple = observed_bulk_tuple(&data, conn.remote_id(), remote, local);
        if cfg.bulk_prewarm && !cfg.probe_direct_via_relay {
            if let Some(tuple) = &tuple {
                log::info!(
                    "iroh bulk prewarm tuple local={} remote={} peer={}",
                    tuple.local,
                    tuple.remote,
                    tuple.peer
                );
            }
        } else {
            log::info!("iroh direct probe pong id={request_id:?} direct_addr={remote}");
        }
        Ok((reply, tuple))
    };
    let outcome = with_probe_reverse(probe, accept_direct_probe_reverse(&data, addr.id)).await;
    if cfg.probe_direct_via_relay {
        return publish_ping_and_close(data, outcome, |(reply, _)| publish(reply)).await;
    }
    close_direct_probe(data, addr.id).await;
    outcome
}

const BULK_PREWARM_TUPLE_UNAVAILABLE: &str = "iroh_bulk_prewarm_tuple_unavailable";
const BULK_PREWARM_REBIND_FAILED: &str = "iroh_bulk_prewarm_rebind_failed";
const BULK_PREWARM_DIRECT_UNAVAILABLE: &str = "iroh_bulk_prewarm_direct_unavailable";
const BULK_PREWARM_PORT_RELEASE: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub(crate) struct BulkPrewarmError(&'static str, String);

impl std::fmt::Display for BulkPrewarmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.0, self.1)
    }
}

impl std::error::Error for BulkPrewarmError {}

async fn wait_for_bulk_port_release(local: SocketAddr) -> io::Result<()> {
    let deadline = tokio::time::Instant::now() + BULK_PREWARM_PORT_RELEASE;
    loop {
        match std::net::UdpSocket::bind(local) {
            Ok(_) => return Ok(()),
            Err(err)
                if err.kind() == io::ErrorKind::AddrInUse
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn dial_prewarmed_bulk(
    key: &SecretKey,
    cfg: &ClientConfig,
    tuple: BulkPrewarmTuple,
    budget: Duration,
) -> Result<(Endpoint, Connection, Route)> {
    wait_for_bulk_port_release(tuple.local)
        .await
        .map_err(|err| {
            BulkPrewarmError(
                BULK_PREWARM_REBIND_FAILED,
                format!("{} did not become available: {err}", tuple.local),
            )
        })?;
    log::info!("iroh bulk prewarm socket released local={}", tuple.local);
    let data = endpoint_with_network(
        key.clone(),
        Some(tuple.local),
        CONTROL_ALPN,
        None,
        cfg.routable,
    )
    .await
    .map_err(|err| {
        BulkPrewarmError(
            BULK_PREWARM_REBIND_FAILED,
            format!("could not bind {}: {err}", tuple.local),
        )
    })?;
    if data.bound_sockets().as_slice() != [tuple.local] {
        let actual = data.bound_sockets();
        data.close().await;
        return Err(BulkPrewarmError(
            BULK_PREWARM_REBIND_FAILED,
            format!("expected {}, got {actual:?}", tuple.local),
        )
        .into());
    }
    log::info!(
        "iroh bulk prewarm rebound local={} remote={} peer={} relay=disabled",
        tuple.local,
        tuple.remote,
        tuple.peer
    );
    let target = EndpointAddr::from_parts(tuple.peer, [TransportAddr::Ip(tuple.remote)]);
    let conn = connect_once(
        &data,
        &target,
        Route::Direct,
        &cfg.relay,
        cfg.routable,
        budget,
    )
    .await;
    match conn {
        Ok((conn, Route::Direct))
            if conn.remote_id() == tuple.peer
                && selected_direct_path(&conn, cfg.routable)
                    .is_some_and(|(remote, _)| remote == tuple.remote) =>
        {
            log::info!(
                "iroh bulk prewarm direct established local={} remote={} peer={}",
                tuple.local,
                tuple.remote,
                tuple.peer
            );
            Ok((data, conn, Route::Direct))
        }
        other => {
            data.close().await;
            let reason = other.err().map_or_else(
                || "authenticated peer did not select the prewarmed address".to_owned(),
                |err| err.to_string(),
            );
            Err(BulkPrewarmError(
                BULK_PREWARM_DIRECT_UNAVAILABLE,
                format!("{}: {reason}", tuple.remote),
            )
            .into())
        }
    }
}

fn spawn_lease_renewer(
    mut writer: crate::control_transport::ControlTransportWriter,
    key: SecretKey,
    target: EndpointId,
    session: String,
    ttl: Duration,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let wait = ttl / RENEW_STEP;
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            // Wake in short slices so a finished session never waits a whole
            // renewal period to join this thread.
            let mut elapsed = Duration::ZERO;
            while elapsed < wait {
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let slice = RENEW_POLL.min(wait - elapsed);
                std::thread::sleep(slice);
                elapsed += slice;
            }
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let Ok(grant) = admission::SignedGrant::issue(&key, target, &session, utc_ms(), ttl)
            else {
                return;
            };
            let Ok(frame) = serde_json::to_string(&Handshake::Renew { grant }) else {
                return;
            };
            if writer.write_message(&frame).is_err() {
                return;
            }
        }
    })
}

fn one_shot_pty_line(transport: &mut ControlTransport, line: String) -> Result<()> {
    transport.write_message(&line)?;
    let Some(reply) = transport.read_message()? else {
        return Err("iroh control connection closed before the reply".into());
    };
    match crate::control_frames::ControlFrame::parse_inbound_result_message(&reply) {
        Ok(crate::control_frames::ControlFrame::ResponseLine(response)) => {
            let value: serde_json::Value =
                serde_json::from_str(response.strip_prefix("@response ").unwrap_or(&response))?;
            if value.get("error").is_some() {
                return Err(response.into());
            }
            println!("{response}");
            Ok(())
        }
        _ => Err("unexpected iroh control reply".into()),
    }
}

/// 准入 lane 的手续: 交一张本机签发的租约, 读到 `admitted` 才算接上。
///
/// PTY 与 bulk 共用这一步 —— 准入契约只有一套 (`specs/rdog-iroh-admission-contract.md`),
/// 两份实现迟早会有一份忘记跟着改。
fn admit_lane(
    transport: &mut ControlTransport,
    key: &SecretKey,
    target: EndpointId,
    session_id: &str,
    ttl: Duration,
) -> Result<()> {
    let grant = admission::SignedGrant::issue(key, target, session_id, utc_ms(), ttl)
        .map_err(|_| "cannot issue an iroh session grant")?;
    transport.write_message(&serde_json::to_string(&Handshake::Admit { grant })?)?;
    log::info!("iroh handshake sent session={session_id}");
    transport.set_read_timeout(Some(CONNECT))?;
    let reply = transport
        .read_message()?
        .ok_or("iroh admission closed before a reply")?;
    log::info!("iroh handshake reply received");
    match serde_json::from_str::<HandshakeReply>(&reply)? {
        HandshakeReply::Admitted => Ok(()),
        HandshakeReply::Refused { code, reason } => Err(format!("{reason} ({code})").into()),
        HandshakeReply::Renewed => Err("unexpected iroh admission reply".into()),
    }
}

/// 等一小会儿看这条连接是不是被 `DENIED` 关掉的 —— 拒绝可能晚于流的 EOF 到达。
async fn denied_close(conn: &Connection) -> bool {
    for _ in 0..20 {
        match conn.close_reason() {
            Some(ConnectionError::ApplicationClosed(close)) => {
                return close.error_code.into_inner() == u64::from(DENIED_CODE)
                    && close.reason.as_ref() == DENIED.as_bytes();
            }
            Some(_) => return false,
            None => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    false
}

fn client_lane(
    mut transport: ControlTransport,
    key: SecretKey,
    target: EndpointId,
    ttl: Duration,
    request: IrohPtyRequest,
) -> Result<()> {
    let session_id = uuid::Uuid::new_v4().to_string();
    admit_lane(&mut transport, &key, target, &session_id, ttl)?;
    transport.set_read_timeout(None)?;
    let one_shot = matches!(
        request,
        IrohPtyRequest::Detach { .. } | IrohPtyRequest::Close { .. }
    );
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let renewer = if one_shot {
        None
    } else {
        Some(spawn_lease_renewer(
            transport.try_clone_writer()?,
            key,
            target,
            session_id,
            ttl,
            stop.clone(),
        ))
    };
    let result: Result<()> = match request {
        IrohPtyRequest::Open { argv, cols, rows } => crate::pty_control::run_pty_client_transport(
            &mut transport,
            crate::pty_control::render_pty_open_line(&argv, cols, rows)?,
            true,
        )
        .map_err(Into::into),
        IrohPtyRequest::Attach {
            session_id,
            cols,
            rows,
        } => crate::pty_control::run_pty_attach_client_transport(
            &mut transport,
            crate::pty_control::render_pty_attach_line(&session_id, cols, rows)?,
            true,
        )
        .map_err(Into::into),
        IrohPtyRequest::Detach { session_id } => one_shot_pty_line(
            &mut transport,
            crate::pty_control::render_pty_detach_line(&session_id)?,
        ),
        IrohPtyRequest::Close { session_id } => one_shot_pty_line(
            &mut transport,
            crate::pty_control::render_pty_close_line(&session_id)?,
        ),
    };
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(renewer) = renewer {
        let _ = renewer.join();
    }
    result
}

/// A PTY request the formal CLI sends over iroh.
pub(crate) enum IrohPtyRequest {
    Open {
        argv: Vec<String>,
        cols: u16,
        rows: u16,
    },
    Attach {
        session_id: String,
        cols: u16,
        rows: u16,
    },
    Detach {
        session_id: String,
    },
    Close {
        session_id: String,
    },
}

pub(crate) fn run_pty_control(path: &Path, name: &str, request: IrohPtyRequest) -> Result<()> {
    if !name_valid(name) {
        return Err("iroh target must be NAMESPACE/NAME".into());
    }
    let cfg: ClientConfig = profile(path)?;
    cfg.check_frame_budget()?;
    let direct_budget = cfg.direct_connect_budget()?;
    cfg.path()?;
    if cfg.probe_direct_via_relay {
        return Err("iroh probe_direct_via_relay is only supported for @ping".into());
    }
    let key = identity(&cfg.key_file)?;
    let ttl = Duration::from_millis(cfg.lease_ttl_ms.unwrap_or(DEFAULT_LEASE_TTL_MS));
    if ttl < admission::MIN_SESSION_TTL || ttl > admission::MAX_SESSION_TTL {
        return Err("iroh lease_ttl_ms is outside the supported range".into());
    }
    let bind = bind_addr(cfg.bind, cfg.routable)?;
    runtime()?.block_on(async {
        let addr = lookup_peer(&cfg, &key, bind, name, None).await?;
        let target = addr.id;
        let (data, conn, actual, _relay_lock) =
            connect_with_path(&key, Some(bind), &addr, &cfg, direct_budget, false).await?;
        log::info!("iroh_path={}", actual.label());
        let (send, read) = timeout(IO, conn.open_bi()).await??;
        let transport =
            ControlTransport::Iroh(IrohLineTransport::new(send, read, cfg.frame_timeout()));
        let result =
            tokio::task::spawn_blocking(move || client_lane(transport, key, target, ttl, request))
                .await?;
        data.close().await;
        result
    })
}

// ---------------------------------------------------------------------------
// Client bulk lane
//
// `rdog control --transport iroh --put/--get` 走的就是这条. 准入 lane 的长连接承载整次尝试
// 的 bulk 请求行, 客户端在每个边界读路径与 relay 计数 —— 路径类别从 `not_applicable` 变成
// `direct` 的唯一来源就在这里. 与 PTY 客户端的区别是请求由 `transfer_cli` 的驱动发出;
// 连接、握手、租约续期与采样由这里提供, 驱动只见 `request` 与 `observe`.
// ---------------------------------------------------------------------------

/// lane 上一次请求为什么失败 —— 重放决策读它, **不读错误文案**。
///
/// 文案会被改写 (`对端在回执前关闭了连接` 之类), 而"这条能不能重放"取决于**来源**:
/// 只有"本端不知道对端做了什么"才值得重放, 连接已死或本端写失败都不值得。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneFailure {
    /// 读回执超时, 那一刻连接**仍开着**: 对端可能已执行, 本端只是没收到答案。
    AckUnansweredLive,
    /// 读回执超时, 但那一刻对端已经关了: 从"没收到答案"退化成"对端没了"。
    AckUnansweredClosed,
    /// 对端在回执前关掉了写半边。
    PeerClosed,
    /// 本端写/读失败、设置超时失败等本机原因。
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneError {
    pub(crate) kind: LaneFailure,
    pub(crate) message: String,
}

impl std::fmt::Display for LaneError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl LaneError {
    fn live(message: String) -> Self {
        Self {
            kind: LaneFailure::AckUnansweredLive,
            message,
        }
    }

    fn closed(message: String) -> Self {
        Self {
            kind: LaneFailure::AckUnansweredClosed,
            message,
        }
    }

    fn local(message: String) -> Self {
        Self {
            kind: LaneFailure::Local,
            message,
        }
    }
}

/// 客户端一条已准入的 bulk lane。
pub(crate) struct IrohBulkLane {
    transport: ControlTransport,
    conn: Connection,
    routable: bool,
    data_route: Route,
    /// 这条数据连接的直连地址是哪条探测给的 (RAI-1205); 回执的 `address_source` 就抄这一格。
    address_source: AddressSource,
    /// 反向探针那两条连接: 它们撑开的映射是这次数据连接的凭据, 关在 lane 收尾时。
    probe_hold: Vec<Connection>,
    /// 反向探针的 relay 独占锁: 锁跟着连接活到收尾 —— 提前放了它, 同 identity 的 relay 接收端
    /// 就可以顶替上来, 等于把这次探针与数据连接的凭据拆掉。
    probe_lock: Option<RelayClientLock>,
    issuer: EndpointId,
    upload_auto: bool,
    /// 客户端本次调用的逻辑 owner token (RAI-526), 随请求的 `owner_token` 发给 daemon。
    owner_token: Option<String>,
    /// 写失败/读超时之后这条流已经接不上了 (字节流可能停在半帧上): 后续请求一律返回同一条
    /// 错误, 不假装还能发第二条。
    poisoned: Option<LaneError>,
    renewal_stop: Arc<AtomicBool>,
    renewal: Option<std::thread::JoinHandle<()>>,
    probe_attempted: bool,
    /// 这条数据连接的路径事件台账 (RAI-501): 关闭的 relay path 的最终字节, 以及是否发生过迁移。
    ledger: Arc<RelayLedger>,
}

impl IrohBulkLane {
    pub(crate) fn address_source(&self) -> AddressSource {
        self.address_source
    }

    pub(crate) fn data_path(&self) -> PathClass {
        match self.data_route {
            Route::Direct => PathClass::Direct,
            Route::Relay => PathClass::Relay,
            Route::Auto => PathClass::Unknown,
        }
    }

    pub(crate) fn parties(&self) -> (EndpointId, EndpointId) {
        (self.issuer, self.conn.remote_id())
    }

    pub(crate) fn set_owner_token(&mut self, token: String) {
        self.owner_token = Some(token);
    }

    pub(crate) fn owner_token(&self) -> Option<&str> {
        self.owner_token.as_deref()
    }

    /// 这条连接的路径台账是否见过一次"数据路径被选中为 relay"。
    ///
    /// 驱动用它在终态把本端 `path_class` 收成 `relay`: 边界采样可能全部落在迁移之前, 只有台账
    /// 知道中间发生过什么 (§3.5)。
    pub(crate) fn migrated_to_relay(&self) -> bool {
        self.ledger.migrated_to_relay()
    }

    pub(crate) fn negotiate_upload(&mut self, transfer_id: &str) -> Result<UploadPolicy> {
        if !self.upload_auto {
            return Ok(UploadPolicy::DirectOnly);
        }
        let line = serde_json::to_string(&Handshake::BulkUploadV1 {
            transfer_id: transfer_id.to_owned(),
            policy: UploadPolicy::Auto,
        })?;
        let response = self.request(&line, IO).map_err(|err| err.message)?;
        let body = response
            .strip_prefix("@response ")
            .ok_or("invalid upload negotiation reply")?;
        let value: serde_json::Value = serde_json::from_str(body)?;
        if value["code"] == LANE_REFUSED_CODE && value["error"] == LANE_REFUSED {
            return Ok(UploadPolicy::DirectOnly);
        }
        if let Some(reason) = value["error"].as_str() {
            return Err(reason.to_owned().into());
        }
        let reply: UploadAgreement = serde_json::from_value(value)?;
        if reply.kind != BULK_UPLOAD_V1 || reply.transfer_id != transfer_id {
            return Err("invalid upload negotiation reply".into());
        }
        Ok(reply.policy)
    }

    /// 一条请求 → 一条回执。失败即把这条流标记为不可再用。
    pub(crate) fn request(
        &mut self,
        line: &str,
        timeout: Duration,
    ) -> std::result::Result<String, LaneError> {
        if let Some(err) = self.poisoned.clone() {
            return Err(err);
        }
        if let Err(err) = self.transport.set_read_timeout(Some(timeout)) {
            return Err(self.poison(LaneError::local(format!("设置读超时失败: {err}"))));
        }
        if let Err(err) = self.transport.write_message(line) {
            return Err(self.poison(LaneError::local(format!(
                "发送失败: {err} ({})",
                self.peer_state()
            ))));
        }
        match self.transport.read_message() {
            Ok(Some(reply)) => Ok(reply),
            Ok(None) => Err(self.poison(LaneError::closed("对端在回执前关闭了连接".to_string()))),
            Err(err) if err.kind() == io::ErrorKind::TimedOut => {
                let message = format!(
                    "{BULK_CHUNK_ACK_UNANSWERED}: 等待回执超时 ({}ms; {})",
                    timeout.as_millis(),
                    self.peer_state()
                );
                // 超时那一刻连接是死是活决定这条错误是"结果未知"还是"对端没了": 前者才有
                // 重放的意义 (对端可能已经落盘), 后者重放只会重传。
                let error = if self.conn.close_reason().is_some() {
                    LaneError::closed(message)
                } else {
                    LaneError::live(message)
                };
                Err(self.poison(error))
            }
            Err(err) => Err(self.poison(LaneError::local(format!(
                "读回执失败: {err} ({})",
                self.peer_state()
            )))),
        }
    }

    pub(crate) fn request_probe(
        &mut self,
        line: &str,
        deadline: Instant,
    ) -> std::result::Result<String, LaneError> {
        if let Some(err) = self.poisoned.clone() {
            return Err(err);
        }
        self.probe_attempted = true;
        self.renewal_stop.store(true, Ordering::Relaxed);
        let ControlTransport::Iroh(transport) = &mut self.transport else {
            return Err(LaneError::local("零负载探针需要 iroh 流".to_string()));
        };
        let result = transport
            .write_message_before(line, Some(deadline))
            .and_then(|()| transport.read_message_before(Some(deadline)));
        match result {
            Ok(Some(reply)) => Ok(reply),
            Ok(None) => Err(self.poison(LaneError::closed("对端在探针回执前关流".to_string()))),
            Err(err) => Err(self.poison(LaneError::local(err.to_string()))),
        }
    }

    /// 本端此刻的路径观测: 门禁判定与本端证据的输入, 与 daemon 侧读的是同一批字段。
    pub(crate) fn observe(&self) -> PathObservation {
        let sampler = PathSampler::Lane {
            conn: &self.conn,
            routable: self.routable,
            ledger: Some(&self.ledger),
        };
        PathObservation {
            class: sampler.sample(),
            direct_addr: sampler.selected_direct_addr(),
            relay: sampler.relay_read(),
        }
    }

    /// 对端连接此刻的状态: "对端已关 (原因 X)" 与 "对端还开着但没回" 是两条完全不同的线索,
    /// 写失败与读超时都把它一起带出来 —— 只报 "connection lost" 会把人指向网络。
    fn peer_state(&self) -> String {
        match self.conn.close_reason() {
            Some(reason) => format!("对端已关: {reason:?}"),
            None => "对端连接仍开着".to_string(),
        }
    }

    fn poison(&mut self, error: LaneError) -> LaneError {
        self.poisoned = Some(error.clone());
        error
    }

    /// 先停续期线程再关流: 它握着这条流的写半边, 关流之后它只会在已关的流上失败。
    ///
    /// 这是这条 lane 唯一的出口 (`with_bulk_lane` 在 body 返回后无条件调用)。
    fn shutdown(mut self) {
        self.renewal_stop.store(true, Ordering::Relaxed);
        let abort = self.probe_attempted || self.poisoned.is_some();
        if abort {
            self.conn.close(0u32.into(), b"bulk lane stopped");
        }
        if let Some(renewal) = self.renewal.take() {
            let _ = renewal.join();
        }
        if !abort {
            let _ = self.transport.close();
        }
        for conn in &self.probe_hold {
            conn.close(0u32.into(), b"upload done");
        }
        drop(self.probe_lock.take());
    }
}

/// 打开一条已准入的 bulk lane, 在它上面跑 `body`, 结束后关连接。
///
/// `body` 在阻塞线程上跑 (行协议是阻塞读写), 整个调用收在一个 tokio runtime 里 ——
/// `IrohLineTransport` 的每次读写都要 `block_on`, runtime 必须活到连接关掉为止。
#[derive(Clone, Copy)]
pub(crate) enum BulkDial {
    Download,
    Upload(UploadPolicy),
    ResumeViaRelay {
        issuer: EndpointId,
        peer: EndpointId,
    },
}

pub(crate) fn with_bulk_lane<T>(
    path: &Path,
    name: &str,
    dial: BulkDial,
    body: impl FnOnce(&mut IrohBulkLane) -> T + Send + 'static,
) -> Result<T>
where
    T: Send + 'static,
{
    if !name_valid(name) {
        return Err("iroh target must be NAMESPACE/NAME".into());
    }
    let mut cfg: ClientConfig = profile(path)?;
    cfg.bulk_prewarm &= !matches!(dial, BulkDial::Download);
    if !matches!(dial, BulkDial::Download) && cfg.path.is_none() {
        cfg.path = Some(Route::Auto);
    }
    let profile_path = cfg.path()?;
    // 配置校验在拨号之前, 使用 profile 原本的预热约束。
    check_client_config(&cfg)?;
    let upload_auto = match (dial, profile_path) {
        (BulkDial::Upload(UploadPolicy::Auto) | BulkDial::ResumeViaRelay { .. }, Route::Auto) => {
            true
        }
        (BulkDial::ResumeViaRelay { .. }, _)
        | (BulkDial::Upload(UploadPolicy::DirectOnly), Route::Relay) => {
            return Err(crate::bulk_path::IROH_DIRECT_PATH_UNAVAILABLE.into());
        }
        _ => false,
    };
    match dial {
        BulkDial::Upload(UploadPolicy::DirectOnly) => cfg.path = Some(Route::Direct),
        BulkDial::ResumeViaRelay { .. } => cfg.path = Some(Route::Relay),
        _ => {}
    }
    let key = identity(&cfg.key_file)?;
    let lock = cfg
        .bulk_prewarm
        .then(|| relay_client_lock(&key, &cfg.relay.url, true))
        .transpose()?;
    let bind = bind_addr(cfg.bind, cfg.routable)?;
    let addr = runtime()?.block_on(lookup_peer(&cfg, &key, bind, name, lock.as_ref()))?;
    if let BulkDial::ResumeViaRelay { issuer, peer } = dial {
        if addr.id != peer || key.public() != issuer {
            return Err("iroh upload identity changed before resume".into());
        }
    }
    let upload = match dial {
        BulkDial::Download => None,
        _ if upload_auto => Some(UploadPolicy::Auto),
        _ => Some(UploadPolicy::DirectOnly),
    };
    with_bulk_lane_at_locked(cfg, addr, key, lock, upload, body)
}

/// profile 里那些与网络无关的约束: 帧预算与租约 TTL 范围。
///
/// 两条都只读 profile, 所以可以在 dial 之前判 —— 坏配置不该先表现成一个网络错误。
fn check_client_config(cfg: &ClientConfig) -> Result<()> {
    cfg.check_frame_budget()?;
    cfg.direct_connect_budget()?;
    if cfg.probe_direct_via_relay {
        return Err("iroh probe_direct_via_relay is only supported for @ping".into());
    }
    if cfg.bulk_prewarm && (!cfg.routable || cfg.path()? != Route::Direct) {
        return Err("iroh bulk_prewarm requires routable mode and path=direct".into());
    }
    let ttl = Duration::from_millis(cfg.lease_ttl_ms.unwrap_or(DEFAULT_LEASE_TTL_MS));
    if ttl < admission::MIN_SESSION_TTL || ttl > admission::MAX_SESSION_TTL {
        return Err("iroh lease_ttl_ms is outside the supported range".into());
    }
    Ok(())
}

/// 目录查找: NAMESPACE/NAME → 对端地址。与 `with_bulk_lane` 同一套手续, 只是单独拿出来,
/// 好让按 endpoint id 直连的调用方跳过查找但仍走同一段连接/握手代码。
async fn lookup_peer(
    cfg: &ClientConfig,
    key: &SecretKey,
    bind: SocketAddr,
    name: &str,
    existing: Option<&RelayClientLock>,
) -> Result<EndpointAddr> {
    let dial = cfg.directory.dial(cfg.routable)?;
    let (lookup, _) = query_directory(
        cfg,
        key,
        bind,
        &dial,
        DirectoryRequest::Lookup {
            name: name.to_owned(),
        },
        existing,
    )
    .await?;
    let DirectoryReply::Found { addr } = lookup else {
        return Err("iroh directory did not find the target".into());
    };
    Ok(addr)
}

async fn query_directory(
    cfg: &ClientConfig,
    key: &SecretKey,
    bind: SocketAddr,
    dial: &DirectoryDial,
    request: DirectoryRequest,
    existing: Option<&RelayClientLock>,
) -> Result<(DirectoryReply, std::time::SystemTime)> {
    let _lock = dial
        .relay
        .as_ref()
        .filter(|relay| !existing.is_some_and(|lock| lock.relay == relay.url))
        .map(|relay| relay_client_lock(key, &relay.url, false))
        .transpose()?;
    let directory = directory_endpoint(
        key.clone(),
        dial.relay.is_none().then_some(bind),
        dial.relay.as_ref(),
        cfg.routable,
    )
    .await?;
    let reply = directory_call(&directory, dial, request, cfg.routable, DIRECTORY_CONNECT).await;
    let received_at = std::time::SystemTime::now();
    directory.close().await;
    Ok((reply?, received_at))
}

/// 已经知道对端地址之后的那一段: 连接、准入握手、租约续期、跑 body、关连接。
#[cfg(test)]
pub(crate) fn with_bulk_lane_at<T>(
    cfg: ClientConfig,
    addr: EndpointAddr,
    body: impl FnOnce(&mut IrohBulkLane) -> T + Send + 'static,
) -> Result<T>
where
    T: Send + 'static,
{
    check_client_config(&cfg)?;
    let key = identity(&cfg.key_file)?;
    let lock = cfg
        .bulk_prewarm
        .then(|| relay_client_lock(&key, &cfg.relay.url, true))
        .transpose()?;
    with_bulk_lane_at_locked(cfg, addr, key, lock, None, body)
}

fn with_bulk_lane_at_locked<T>(
    cfg: ClientConfig,
    addr: EndpointAddr,
    key: SecretKey,
    prewarm_lock: Option<RelayClientLock>,
    upload: Option<UploadPolicy>,
    body: impl FnOnce(&mut IrohBulkLane) -> T + Send + 'static,
) -> Result<T>
where
    T: Send + 'static,
{
    let direct_budget = cfg.direct_connect_budget()?;
    let ttl = Duration::from_millis(cfg.lease_ttl_ms.unwrap_or(DEFAULT_LEASE_TTL_MS));
    let bind = bind_addr(cfg.bind, cfg.routable)?;
    runtime()?.block_on(async move {
        let target = addr.id;
        let upload_auto = upload == Some(UploadPolicy::Auto);
        let UploadDial {
            endpoint: data,
            conn,
            route: actual,
            relay_lock: _relay_lock,
            source: address_source,
            hold: probe_hold,
            probe_lock,
        } = if cfg.bulk_prewarm {
            let (_, tuple) = direct_ping_probe(
                key.clone(),
                bind,
                &addr,
                &cfg,
                direct_budget,
                "@ping",
                None,
                |_| {},
            )
            .await
            .map_err(|err| BulkPrewarmError(BULK_PREWARM_TUPLE_UNAVAILABLE, err.to_string()))?;
            let tuple = tuple.ok_or_else(|| {
                BulkPrewarmError(
                    BULK_PREWARM_TUPLE_UNAVAILABLE,
                    "selected path has no verifiable local UDP tuple".into(),
                )
            })?;
            drop(prewarm_lock);
            let (data, conn, actual) =
                dial_prewarmed_bulk(&key, &cfg, tuple, direct_budget).await?;
            UploadDial {
                endpoint: data,
                conn,
                route: actual,
                relay_lock: None,
                source: AddressSource::Forward,
                hold: Vec::new(),
                probe_lock: None,
            }
        } else if upload.is_some() && cfg.path.unwrap_or(Route::Auto) != Route::Relay {
            // 上传: 前向直连 → 反向探针给的地址 → relay (`auto`)。下载与显式 relay 的续传
            // 仍走原来的 `connect_with_path` —— 反向选路只服务于上传方向 (RAI-1205)。
            connect_upload(&key, Some(bind), &addr, &cfg, direct_budget, upload_auto)
                .await
                .map_err(|err| {
                    let reason = if upload_auto {
                        crate::bulk_path::IROH_UPLOAD_ROUTE_UNAVAILABLE
                    } else if upload.is_some() && cfg.path == Some(Route::Direct) {
                        crate::bulk_path::IROH_DIRECT_PATH_UNAVAILABLE
                    } else {
                        return err;
                    };
                    format!("{reason}: {err}").into()
                })?
        } else {
            let (data, conn, actual, lock) =
                connect_with_path(&key, Some(bind), &addr, &cfg, direct_budget, upload_auto)
                    .await?;
            let source = match actual {
                Route::Relay => AddressSource::Relay,
                _ => AddressSource::Forward,
            };
            UploadDial {
                endpoint: data,
                conn,
                route: actual,
                relay_lock: lock,
                source,
                hold: Vec::new(),
                probe_lock: None,
            }
        };
        log::info!("iroh_path={}", actual.label());
        let (send, read) = timeout(IO, conn.open_bi()).await??;
        let mut transport =
            ControlTransport::Iroh(IrohLineTransport::new(send, read, cfg.frame_timeout()));
        // 握手与 body 都必须跑在**阻塞线程**上。
        //
        // `IrohLineTransport` 的每次读写都是 `handle.block_on(...)` (它要在一个同步接口后面驱动
        // 异步流); 而这里的外层已经是 `runtime().block_on(...)`, 在 async 上下文里再 block_on 自己
        // 会 panic: "Cannot start a runtime from within a runtime"。PTY 客户端一直是把整段行 I/O
        // 放进 `spawn_blocking` 的 (`client_lane`), 这里之前把握手留在了 async 块里 —— 回环集成测试
        // 用的是一次性 TCP 替身, 照不到这一格, 所以真机第一次跑 `--put` 就炸。
        let probe = conn.clone();
        let routable = cfg.routable;
        // 订阅要在这里 (异步侧) 建立: 闭包里是阻塞线程, 重新起订阅既晚于握手, 也得再拿一次
        // 运行时句柄。台账 `'static`, 进闭包不会推迟流 I/O。
        let ledger = RelayLedger::start(&conn);
        let outcome = tokio::task::spawn_blocking(move || {
            let session = uuid::Uuid::new_v4().to_string();
            if let Err(err) = admit_lane(&mut transport, &key, target, &session, ttl) {
                // "是不是被 DENIED 关的"要 conn 与 runtime 才判得出来, 交回 async 侧。
                return Err((err.to_string(), true));
            }
            if let Err(err) = transport.set_read_timeout(None) {
                return Err((format!("清不掉握手读超时: {err}"), false));
            }
            let renewal_stop = Arc::new(AtomicBool::new(false));
            let renewal = match transport.try_clone_writer() {
                Ok(writer) => spawn_lease_renewer(
                    writer,
                    key.clone(),
                    target,
                    session,
                    ttl,
                    renewal_stop.clone(),
                ),
                Err(err) => return Err((format!("续期写半边拿不到: {err}"), false)),
            };
            let mut lane = IrohBulkLane {
                transport,
                conn,
                routable,
                data_route: actual,
                address_source,
                probe_hold,
                probe_lock,
                issuer: key.public(),
                upload_auto,
                owner_token: None,
                poisoned: None,
                renewal_stop,
                renewal: Some(renewal),
                probe_attempted: false,
                ledger,
            };
            let value = body(&mut lane);
            lane.shutdown();
            Ok(value)
        })
        .await
        .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { err.to_string().into() })?;
        let outcome = match outcome {
            Ok(value) => value,
            Err((message, true)) => {
                // 未开准入策略的对端在第一条非 `@ping` 行上就拒 (`serve_ping`), 然后按 DENIED 关流:
                // 那是"这条入口不承载 bulk"的能力事实, 与路径类别无关, 重试也没有用。
                let refused = if denied_close(&probe).await {
                    format!(
                        "{}: 对端没有准入 lane (没有 policy_file), 不承载 bulk: {message}",
                        crate::bulk_path::IROH_BULK_PATH_PIN_UNAVAILABLE
                    )
                } else {
                    message
                };
                data.close().await;
                return Err(refused.into());
            }
            Err((message, false)) => {
                data.close().await;
                return Err(message.into());
            }
        };
        data.close().await;
        Ok(outcome)
    })
}

pub(crate) struct IrohLineTransport {
    handle: Handle,
    send: Arc<Mutex<SendStream>>,
    guard: Arc<FrameGuard>,
    read: RecvStream,
    read_timeout: Option<Duration>,
    buffered: Vec<u8>,
    eof: bool,
}

pub(crate) struct IrohLineWriter {
    handle: Handle,
    send: Arc<Mutex<SendStream>>,
    guard: Arc<FrameGuard>,
}

impl IrohLineTransport {
    fn new(send: SendStream, read: RecvStream, frame_timeout: Duration) -> Self {
        Self {
            handle: Handle::current(),
            send: Arc::new(Mutex::new(send)),
            guard: Arc::new(FrameGuard::new(frame_timeout)),
            read,
            read_timeout: Some(IO),
            buffered: Vec::new(),
            eof: false,
        }
    }

    pub(crate) fn read_message(&mut self) -> io::Result<Option<String>> {
        self.read_message_before(None)
    }

    fn read_message_before(&mut self, deadline: Option<Instant>) -> io::Result<Option<String>> {
        loop {
            let deadline = deadline.map(probe_deadline).transpose()?;
            if let Some(line) = take_line(&mut self.buffered) {
                return Ok(Some(line));
            }
            if self.eof {
                return Ok(take_remainder(&mut self.buffered));
            }
            let handle = self.handle.clone();
            let wait = self.read_timeout;
            let read = &mut self.read;
            let mut chunk = [0_u8; 16 * 1024];
            let outcome = handle.block_on(async {
                match (deadline, wait) {
                    (Some(deadline), _) => timeout_at(deadline, read.read(&mut chunk)).await,
                    (None, Some(wait)) => timeout(wait, read.read(&mut chunk)).await,
                    (None, None) => return Ok(read.read(&mut chunk).await),
                }
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "iroh line read timed out"))
            });
            match outcome?.map_err(io::Error::other)? {
                None => self.eof = true,
                Some(bytes) => {
                    self.buffered.extend_from_slice(&chunk[..bytes]);
                    if self.buffered.len() > crate::control_line_read::MAX_CONTROL_MESSAGE_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "iroh control message exceeds the line limit",
                        ));
                    }
                }
            }
        }
    }

    pub(crate) fn write_message(&mut self, message: &str) -> io::Result<()> {
        self.write_message_before(message, None)
    }

    fn write_message_before(&mut self, message: &str, deadline: Option<Instant>) -> io::Result<()> {
        write_line(&self.handle, &self.send, &self.guard, message, deadline)
    }

    pub(crate) fn try_clone_writer(&self) -> IrohLineWriter {
        IrohLineWriter {
            handle: self.handle.clone(),
            send: self.send.clone(),
            guard: self.guard.clone(),
        }
    }

    pub(crate) fn set_read_timeout(&mut self, duration: Option<Duration>) {
        self.read_timeout = duration;
    }

    pub(crate) fn close(self) -> io::Result<()> {
        let send = self.send.clone();
        self.handle.block_on(async move {
            let mut stream = send.lock().expect("iroh send stream");
            stream.finish().map_err(io::Error::other)?;
            let stopped = timeout(IO, stream.stopped())
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "iroh close timed out"))?
                .map_err(io::Error::other)?;
            if stopped.is_some() {
                // The peer read the last frame and closed its receive half first;
                // finishing our send half is already complete.
                log::debug!("iroh peer closed its receive half before ours");
            }
            Ok(())
        })
    }
}

impl IrohLineWriter {
    pub(crate) fn write_message(&mut self, message: &str) -> io::Result<()> {
        write_line(&self.handle, &self.send, &self.guard, message, None)
    }
}

pub(crate) const FRAME_BROKEN: &str = "iroh_frame_broken";

/// 一次请求的回执在预算内没回来, 而连接**还开着**。
///
/// 命名空间是 `bulk_` 不是 `iroh_`: 它不是路径事实 (specs/rdog-bulk-direct-only-spec.md 的
/// 稳定码总表规定 `iroh_*` 只回答"路径是什么"), 而是"这条请求的结果未知"。
///
/// 它是"本端不知道对端做了什么"的标记, 不是"对端没做": 上传的 chunk 载荷在请求行里, 对端可能
/// 已经把字节落盘再写回执, 而回执帧没回来。所以这条错误**必须可重拨续传** —— 拨一条新连接、
/// 用同一个 `transfer_id` 与 `resume:true` 重新 open, 以 daemon 回的 `written` 为真相源接着传,
/// 而不是把这次尝试当成"零字节、整次失败"。它**不自动重拨**: daemon 没有"已提交结果"可
/// 回放, 盲目重开会让已提交的上传从 0 重传并替换成品 (同 ID 幂等续传见 RAI-711)。
pub(crate) const BULK_CHUNK_ACK_UNANSWERED: &str = "bulk_chunk_ack_unanswered";
/// A frame write may not be cut shorter than this; below it a healthy relay hop
/// already looks like a dead link.
const MIN_FRAME_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_FRAME_TIMEOUT: Duration = Duration::from_secs(120);

/// 一条帧最慢仍应成功的链路吞吐 (字节/秒), 96 KiB/s ≈ 0.77 Mbit/s —— 比真实 relay 的常见下限
/// 还保守一档。它的唯一用途是给"大帧的写预算"兜一个下限: 一帧要 `帧长 / 这个速率` 秒才传得完,
/// 少于这个时间就不该判它超时。
const MIN_FRAME_BYTES_PER_SEC: u64 = 96 * 1024;

/// 一帧的写预算: 取 profile 里的 `frame_timeout_ms` 与"按最慢目标链路算出来该给的时间"的较大值。
///
/// 固定 3 s 对 ~6.7 MB 的 bulk 帧是不够的 (noq 单流窗口 1.25 MB, `write_all` 要等对端边读边
/// 腾窗口): 一条 2 MB/s 的链路光是把这个帧喂进窗口就要 3 s 以上, 于是"慢但可用"的网络会被
/// 判成坏帧、把整条 lane 打成 poison。让预算随帧长走, 慢链路才有机会把帧传完。
fn frame_write_budget(frame_len: usize, configured: Duration) -> Duration {
    let by_size = Duration::from_millis(frame_len as u64 * 1000 / MIN_FRAME_BYTES_PER_SEC);
    configured.max(by_size)
}

fn frame_budget(raw: Option<u64>) -> Result<Duration> {
    let timeout = raw.map_or(IO, Duration::from_millis);
    if timeout < MIN_FRAME_TIMEOUT || timeout > MAX_FRAME_TIMEOUT {
        return Err(format!(
            "iroh frame_timeout_ms must be between {} and {} ms",
            MIN_FRAME_TIMEOUT.as_millis(),
            MAX_FRAME_TIMEOUT.as_millis()
        )
        .into());
    }
    Ok(timeout)
}

pub(crate) struct FrameGuard {
    broken: AtomicBool,
    timeout: Duration,
}

impl FrameGuard {
    fn new(timeout: Duration) -> Self {
        Self {
            broken: AtomicBool::new(false),
            timeout,
        }
    }

    /// Hands the framed bytes to `write`, which must either store the whole frame
    /// or report a failure.
    fn ensure_intact(&self) -> io::Result<()> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(io::Error::other(FRAME_BROKEN));
        }
        Ok(())
    }

    /// Void the stream from inside a write that still holds it.
    fn mark_broken(&self) {
        self.broken.store(true, Ordering::SeqCst);
    }

    fn write<F>(&self, message: &str, write: F) -> io::Result<()>
    where
        F: FnOnce(&[u8]) -> io::Result<()>,
    {
        self.ensure_intact()?;
        let frame = frame_bytes(message)?;
        match write(&frame) {
            Ok(()) => Ok(()),
            Err(err) => {
                // A write that failed or ran out of time may have left part of this
                // frame on the stream. Later frames would then be read misaligned,
                // so this connection is done: abort it instead of writing more.
                self.mark_broken();
                Err(err)
            }
        }
    }
}

fn frame_bytes(message: &str) -> io::Result<Vec<u8>> {
    if message.len() > crate::control_line_read::MAX_CONTROL_MESSAGE_BYTES
        || message.contains(['\n', '\r'])
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid iroh line frame",
        ));
    }
    let mut frame = Vec::with_capacity(message.len() + 1);
    frame.extend_from_slice(message.as_bytes());
    frame.push(b'\n');
    Ok(frame)
}

fn write_line(
    handle: &Handle,
    send: &Arc<Mutex<SendStream>>,
    guard: &FrameGuard,
    message: &str,
    deadline: Option<Instant>,
) -> io::Result<()> {
    let send = send.clone();
    guard.write(message, |frame| {
        handle.block_on(async move {
            let mut stream = if deadline.is_some() {
                send.try_lock()
                    .map_err(|_| io::Error::other("iroh probe send stream is busy"))?
            } else {
                send.lock().expect("iroh send stream")
            };
            // A writer that failed while this one waited for the lock has already
            // truncated the stream, so ask again now that the lock is held.
            guard.ensure_intact()?;
            let written = match deadline {
                Some(deadline) => {
                    timeout_at(probe_deadline(deadline)?, stream.write_all(frame)).await
                }
                None => {
                    timeout(
                        frame_write_budget(frame.len(), guard.timeout),
                        stream.write_all(frame),
                    )
                    .await
                }
            };
            let outcome = match written {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(io::Error::other(err)),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "iroh line write timed out",
                )),
            };
            if outcome.is_err() {
                // Publish the broken state before this lock is released: a writer
                // that acquires it next must not append behind a half frame.
                guard.mark_broken();
            }
            outcome
        })
    })
}

fn probe_deadline(deadline: Instant) -> io::Result<tokio::time::Instant> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "iroh probe deadline elapsed",
        ));
    }
    Ok(deadline.into())
}

fn take_line(buffered: &mut Vec<u8>) -> Option<String> {
    let end = buffered.iter().position(|byte| *byte == b'\n')?;
    let mut line: Vec<u8> = buffered.drain(..=end).collect();
    line.pop();
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Some(String::from_utf8_lossy(&line).into_owned())
}

fn take_remainder(buffered: &mut Vec<u8>) -> Option<String> {
    if buffered.is_empty() {
        return None;
    }
    let line = String::from_utf8_lossy(buffered).into_owned();
    buffered.clear();
    Some(line)
}
