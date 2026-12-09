//! 接收端网关映射的驱动: 申请、续租、归还都由这里从**当前接口**发出, 不再交给会自己选路的库。
//!
//! 锁定的 `portmapper` 0.19.3 只把"最近一次拿到的外地址"当作通知面: 申请与自主续租在库内重新
//! 选路、重新探测, 调用方既固定不了源地址也看不到"这次请求到底发给了谁"。本模块把这三件事
//! 收回到一个显式 `Link`(源地址 + 网关 + 实际数据监听口) 上, 于是:
//!
//! - 申请/续租的包只从 `link.source` 发出、只发给 `link.gateway`;
//! - 归还的包同样只从这条 link 发出, 并且只按**内网口**发 —— RFC 6886 的映射以内网 ip:port 为键,
//!   所以这条零时长请求只能删掉本实例自己的映射, 不可能是别人的;
//! - 地址已经不在本机、或网关已经不是这一台时, 包根本发不出去, 于是如实报 `ExpiryBound`,
//!   而不是把"进了队列"说成"已释放"。
//!
//! 协议面收两侧: NAT-PMP 自己讲, 因为它的归还以内网口为键; UPnP 走 `igd-next`, 但**只申请与
//! 续租**。UPnP 的删除请求只带协议与外端口, 没有归属条件, 所以这里从不发删除, 归还靠租约到期
//! (见 [`ReleaseFact::Unowned`])。
//!
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

use super::Result;

/// 一次租约所属的那条 link。源地址、网关、数据监听口三者任一变化都是另一条 link。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Link {
    pub(crate) source: Ipv4Addr,
    pub(crate) gateway: Ipv4Addr,
    pub(crate) local_port: NonZeroU16,
}

impl Link {
    fn local(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.source, 0)
    }
}

/// What the daemon will ask a gateway for.
///
/// PCP is deliberately absent: the pinned `portmapper` re-issues it with a fresh
/// nonce, and RFC 6887 §15 makes that a new mapping rather than a renewal of the
/// one we hold, so this lane could neither renew nor give back what it asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Protocol {
    /// RFC 6886. Release is keyed on our own internal port, so it can only ever
    /// give back our own lease.
    NatPmp,
    /// UPnP IGD. Asked for and renewed through `igd-next`; never deleted, because
    /// an IGD delete names only the protocol and the external port.
    Upnp,
}

/// 一次成功申请到的租约。
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Lease {
    pub(crate) link: Link,
    pub(crate) protocol: Protocol,
    pub(crate) external: SocketAddrV4,
    pub(crate) lifetime: Duration,
    /// 网关给的租约走到哪一刻。到期后这条地址不再属于我们, 即使还没人告诉我们。
    pub(crate) expires_at: Instant,
    /// 下一次该向网关续租的时刻: 寿命的一半。按数据面重问 (每 5 s 一次) 会把
    /// 一个两小时的租约问成每小时 720 次, 那是网关限流的来源, 不是保险。
    pub(crate) due_at: Instant,
}

impl Lease {
    /// 这条租约现在还算不算: 到期即失效, 与网关是否回过话无关。
    pub(crate) fn live(&self, now: Instant) -> bool {
        now < self.expires_at
    }
}

/// 一次续租的结果。三种都要能被调用方分别处理:
/// 网关说仍然持有、网关换了个外端口、网关明确说不再持有。
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Renewal {
    /// 续租成功, 外地址没变: 带着网关这次给的寿命, 到期时间要跟着后移。
    Held(Lease),
    /// 网关把同一个内网口续到了另一个外端口。旧外端口在网关侧已经不存在,
    /// 没有可归还的对象 —— 采纳新租约即可, 不能拿内网口去发零时长请求
    /// (那会打掉刚拿到的这一条)。
    Moved(Lease),
    /// 网关回了话且结果非零: 它已经不认为我们持有这条映射。
    Refused(u16),
    /// 重传之后仍然没有回话。这不是"映射没了"的证据: 按 RFC 6886, 租约到期之前这条
    /// 映射仍然属于我们, 所以调用方**不发零时长请求、不换端口**, 只是把下一次尝试排到
    /// 下个心跳 (5 s)。候选在连续 `UNANSWERED_LIMIT` 轮无回话后才撤下, 租约本身一直
    /// 留到到期。
    Unreachable,
}

/// 归还的结果 —— 只说得出的事, 不说"大概删了"。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ReleaseFact {
    /// 包已经发到持有该租约的网关, 且协议本身以本实例为键 (NAT-PMP 按内网口)。
    Sent,
    /// 这条 link 已经不属于本机(地址没了或网关变了), 包发不出去: 只剩租约自己到期。
    ExpiryBound,
    /// 协议本身没有带归属条件的删除 (UPnP 只按外端口), 所以不发删除请求:
    /// 这条映射会自己到期, 时长见 [`UPNP_LIFETIME`]。
    Unowned,
}

impl ReleaseFact {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::ExpiryBound => "expiry_bound",
            Self::Unowned => "unowned",
        }
    }
}

const SERVER_PORT: u16 = 5351;
const NAT_PMP_LIFETIME: u32 = 2 * 60 * 60;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(700);
/// RFC 6886 §3.1: 一问一答的超时从 250 ms 起, 每次重传翻倍。三次尝试合计约
/// 1.75 s, 足够掩掉一次丢包, 又不会让一次申请拖住整个续期循环。
const REPLY_TIMEOUT: Duration = Duration::from_millis(250);
const SEND_ATTEMPTS: u32 = 3;
/// 续租节奏: 网关寿命的一半, 夹在 [5 s, 1 h]。寿命短到连 5 s 都撑不住时
/// (`renew_after` 返回 None) 这条 grant 不能用 —— 它会在我们回头问之前失效。
const MIN_RENEW: Duration = Duration::from_secs(5);
const MAX_RENEW: Duration = Duration::from_secs(60 * 60);

/// 这条租约该隔多久续一次, 以及它值不值得要。
pub(crate) fn renew_after(lifetime: Duration) -> Option<Duration> {
    let half = lifetime / 2;
    (half >= MIN_RENEW).then(|| half.min(MAX_RENEW))
}

/// UPnP 租约时长。比 NAT-PMP 那两小时短得多, 理由不是协议而是我们自己的短板:
/// 这条映射**不能删** (IGD 的删除没有归属条件), 所以一个崩掉的 daemon 留下的条目只能等
/// 它自己到期。十分钟让这种情况最快自愈, 代价只是每五分钟一次的 upsert。
pub(crate) const UPNP_LIFETIME: u32 = 10 * 60;
/// SSDP 搜索窗口。与上游 `portmapper` 同一个量级: 找不到就必须很快放弃,
/// 否则每轮续期都会被一个不存在的 IGD 拖住。
const UPNP_SEARCH_TIMEOUT: Duration = Duration::from_secs(1);
/// An IGD that is not on this link is worth one more look before giving up.
const UPNP_SEARCH_ATTEMPTS: usize = 2;
const UPNP_DESCRIPTION: &str = "rdog-receiver";

/// 绑一个只用于控制请求的 socket: 源地址就是 link 的源地址, 端口由内核分配。
///
/// 这一步同时是归属判据: 本机已经没有那个地址时这里就失败, 调用方因此拿不到可以发请求的
/// socket, 也就不会把请求发给一个它已经不属于的网关。
/// 控制 socket 只和这一台网关说话。`connect` 让内核滤掉其它来源的回复 —— 外部地址请求和
/// 映射请求走同一个五元组, 而网关回两条的类型不同; 没这层过滤, 先到的外地址回复会被当成
/// 映射回复吞掉, 映射回复再被外地址请求吞掉, 每一步都超时。
async fn control_socket(link: &Link) -> Result<UdpSocket> {
    let socket = UdpSocket::bind(link.local()).await.map_err(|err| {
        format!(
            "iroh gateway mapping cannot bind source {}: {err}",
            link.local()
        )
    })?;
    socket.connect((link.gateway, SERVER_PORT)).await?;
    Ok(socket)
}

/// RFC 6886 的映射请求。`external_port` 非零时是建议值: 网关能保留就保留这个外端口。
/// 续租建议持有时用的那个 —— 网关自由换一个时就不是同一份租约了, 那个状态由调用方
/// 按新获取处理。
pub(crate) fn nat_pmp_request(
    local_port: NonZeroU16,
    external_port: u16,
    lifetime: u32,
) -> [u8; 12] {
    let mut buf = [0u8; 12];
    buf[1] = 1; // MapUdp
    buf[4..6].copy_from_slice(&local_port.get().to_be_bytes());
    buf[6..8].copy_from_slice(&external_port.to_be_bytes());
    buf[8..12].copy_from_slice(&lifetime.to_be_bytes());
    buf
}

/// 解析映射响应: 外端口、外地址、网关给的租约秒数。
///
/// 形状按 RFC 6886 §3.3: version, op|0x80, result(2), epoch(4), 内网口(2), 外端口(2), 租约(4)。
/// 内网口必须是我们自己的那个, 否则这条响应不属于本实例的请求。
pub(crate) fn parse_nat_pmp_mapping(
    buf: &[u8],
    local_port: NonZeroU16,
) -> std::result::Result<(u16, Duration), &'static str> {
    if buf.len() != 16 {
        return Err("nat_pmp_malformed");
    }
    if buf[0] != 0 || buf[1] & 0x80 == 0 || buf[1] & 0x7f != 1 {
        return Err("nat_pmp_not_a_mapping_reply");
    }
    let result = u16::from_be_bytes([buf[2], buf[3]]);
    if result != 0 {
        return Err("nat_pmp_refused");
    }
    let internal = u16::from_be_bytes([buf[8], buf[9]]);
    if internal != local_port.get() {
        return Err("nat_pmp_wrong_local_port");
    }
    let external = u16::from_be_bytes([buf[10], buf[11]]);
    if external == 0 {
        return Err("nat_pmp_zero_external_port");
    }
    let lifetime = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
    Ok((external, Duration::from_secs(lifetime.into())))
}

/// 一条 UDP 应答。同一控制 socket 上只有两种回复: 外地址应答(版本+op 0x80)和映射应答(0x81)。
#[derive(Debug)]
enum NatPmpReply {
    Address(Ipv4Addr),
    Mapping {
        internal: u16,
        external: u16,
        lifetime: u32,
        result: u16,
    },
}

fn read_nat_pmp(buf: &[u8]) -> Option<NatPmpReply> {
    if buf.len() < 12 || buf[0] != 0 || buf[1] & 0x80 == 0 {
        return None;
    }
    match buf[1] & 0x7f {
        0 => parse_nat_pmp_address(buf).map(NatPmpReply::Address),
        1 if buf.len() == 16 => Some(NatPmpReply::Mapping {
            result: u16::from_be_bytes([buf[2], buf[3]]),
            internal: u16::from_be_bytes([buf[8], buf[9]]),
            external: u16::from_be_bytes([buf[10], buf[11]]),
            lifetime: u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
        }),
        _ => None,
    }
}

/// 发一个映射请求并等到它的应答, 收不到就按 RFC 6886 §3.1 重传。
///
/// `None` 表示重传之后仍然没有回话: 这与"网关回了拒绝"是两件事, 调用方必须分开处理 ——
/// 丢一个包不等于网关删了这条映射。外地址应答若先到会被收下, 它对这份租约同样是证据。
async fn ask_mapping(
    socket: &UdpSocket,
    request: &[u8],
) -> Result<Option<(NatPmpReply, Option<Ipv4Addr>)>> {
    let mut address = None;
    for attempt in 0..SEND_ATTEMPTS {
        socket.send(request).await?;
        let window = REPLY_TIMEOUT * 2u32.pow(attempt);
        let deadline = Instant::now() + window;
        loop {
            let mut buf = [0u8; 16];
            match tokio::time::timeout_at(deadline.into(), socket.recv(&mut buf)).await {
                Ok(Ok(len)) => match read_nat_pmp(&buf[..len]) {
                    Some(NatPmpReply::Address(ip)) => address = Some(ip),
                    Some(reply @ NatPmpReply::Mapping { .. }) => return Ok(Some((reply, address))),
                    None => {}
                },
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => break,
            }
        }
    }
    Ok(None)
}

/// 网关的外网地址。单独的 socket、单独的请求, 不掺进映射交换里; 同样按 §3.1 重传。
async fn nat_pmp_external_address(link: &Link) -> Result<Option<Ipv4Addr>> {
    let socket = control_socket(link).await?;
    for attempt in 0..SEND_ATTEMPTS {
        socket.send(&[0u8, 0u8]).await?;
        let window = REPLY_TIMEOUT * 2u32.pow(attempt);
        let deadline = Instant::now() + window;
        loop {
            let mut buf = [0u8; 16];
            match tokio::time::timeout_at(deadline.into(), socket.recv(&mut buf)).await {
                Ok(Ok(len)) => {
                    if let Some(NatPmpReply::Address(ip)) = read_nat_pmp(&buf[..len]) {
                        return Ok(Some(ip));
                    }
                }
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => break,
            }
        }
    }
    Ok(None)
}

/// Parse the external-address reply: version, op|0x80, result(2), epoch(4),
/// then the four address bytes. The epoch sits where the address does not, so
/// reading it as an address is the failure this function exists to prevent.
pub(crate) fn parse_nat_pmp_address(buf: &[u8]) -> Option<Ipv4Addr> {
    if buf.len() < 12 || buf[0] != 0 || buf[1] != 0x80 || buf[2..4] != [0, 0] {
        return None;
    }
    Some(Ipv4Addr::new(buf[8], buf[9], buf[10], buf[11]))
}

async fn nat_pmp_acquire(link: &Link) -> Result<Lease> {
    let socket = control_socket(link).await?;
    let Some((reply, address)) = ask_mapping(
        &socket,
        &nat_pmp_request(link.local_port, 0, NAT_PMP_LIFETIME),
    )
    .await?
    else {
        return Err("nat_pmp_no_reply".into());
    };
    let NatPmpReply::Mapping {
        internal,
        external: external_port,
        lifetime,
        result,
    } = reply
    else {
        return Err("nat_pmp_malformed".into());
    };
    if result != 0 {
        return Err("nat_pmp_refused".into());
    }
    if internal != link.local_port.get() {
        return Err("nat_pmp_wrong_local_port".into());
    }
    if external_port == 0 {
        return Err("nat_pmp_zero_external_port".into());
    }
    let lifetime = Duration::from_secs(lifetime.into());
    let Some(due) = renew_after(lifetime) else {
        return Err("nat_pmp_lifetime_too_short".into());
    };
    let address = match address {
        Some(ip) => ip,
        None => nat_pmp_external_address(link)
            .await?
            .ok_or("nat_pmp_no_address")?,
    };
    Ok(Lease {
        link: *link,
        protocol: Protocol::NatPmp,
        external: SocketAddrV4::new(address, external_port),
        lifetime,
        expires_at: Instant::now() + lifetime,
        due_at: Instant::now() + due,
    })
}

/// 续租: 同一条 link、同一个内网口再请求一次。
///
/// 网关把同一个内网口续到**另一个**外端口时, 回来的外端口与旧租约不同 —— 那已经不是同一份
/// 租约了, 调用方必须按新租约处理, 不能把旧外地址继续公布。
async fn nat_pmp_renew(held: &Lease) -> Result<Renewal> {
    let socket = control_socket(&held.link).await?;
    // Suggesting the port we hold is what makes "still held" observable: a gateway
    // that keeps granting it is renewing the same lease, while one that answers
    // with another port has already dropped this one.
    let Some((reply, address)) = ask_mapping(
        &socket,
        &nat_pmp_request(held.link.local_port, held.external.port(), NAT_PMP_LIFETIME),
    )
    .await?
    else {
        return Ok(Renewal::Unreachable);
    };
    let NatPmpReply::Mapping {
        internal,
        external: external_port,
        lifetime,
        result,
    } = reply
    else {
        return Err("nat_pmp_malformed".into());
    };
    if result != 0 {
        return Ok(Renewal::Refused(result));
    }
    if internal != held.link.local_port.get() {
        return Err("nat_pmp_wrong_local_port".into());
    }
    if external_port == 0 {
        return Err("nat_pmp_zero_external_port".into());
    }
    let lifetime = Duration::from_secs(lifetime.into());
    let Some(due) = renew_after(lifetime) else {
        // A grant this short lapses before we could ask again: not held.
        return Ok(Renewal::Refused(result));
    };
    // The reply carries the port; the address only when the gateway volunteered
    // one in this same exchange. Ask for it when it did not: a WAN address that
    // moved while the port stayed the same (PPPoE or CGNAT re-lease) would
    // otherwise leave a dead candidate published until this process exits.
    let address = match address {
        Some(ip) => ip,
        None => nat_pmp_external_address(&held.link)
            .await?
            .unwrap_or_else(|| *held.external.ip()),
    };
    let renewed = Lease {
        external: SocketAddrV4::new(address, external_port),
        lifetime,
        expires_at: Instant::now() + lifetime,
        due_at: Instant::now() + due,
        ..held.clone()
    };
    Ok(if external_port == held.external.port() {
        Renewal::Held(renewed)
    } else {
        Renewal::Moved(renewed)
    })
}

/// 这一条 link 上能找到的 IGD。搜索绑定 `link.source`, 于是 SSDP 只从本实例
/// 那条接口发出 —— 也只会拿到那一条接口上的网关回话。
/// 这一条 link 上能找到的 IGD。
///
/// 搜索绑定 `link.source`, 于是 SSDP 只从本实例那条接口发出; 但 `igd-next` 接受任何
/// 主机应答, 所以拿到结果之后还要核对它就是 `link.gateway` —— 多网卡 (LAN + 第二网卡
/// 或 VPN) 时, 另一张网卡上的 IGD 会给我们一个它根本转发不到 `link.source` 的外端口。
/// 对不上就丢掉重找, 与 NAT-PMP 那边 `connect` 钉住网关是同一个口径。
async fn upnp_gateway(link: &Link) -> Result<igd_next::aio::Gateway<igd_next::aio::tokio::Tokio>> {
    let mut last = "upnp_no_gateway".to_string();
    for _ in 0..UPNP_SEARCH_ATTEMPTS {
        let options = igd_next::SearchOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(link.source), 0),
            timeout: Some(UPNP_SEARCH_TIMEOUT),
            single_search_timeout: Some(UPNP_SEARCH_TIMEOUT),
            ..Default::default()
        };
        match tokio::time::timeout(
            UPNP_SEARCH_TIMEOUT,
            igd_next::aio::tokio::search_gateway(options),
        )
        .await
        {
            Ok(Ok(gateway)) if gateway.addr.ip() == IpAddr::V4(link.gateway) => return Ok(gateway),
            Ok(Ok(gateway)) => {
                last = format!(
                    "upnp_gateway_mismatch: answered by {} not {}",
                    gateway.addr.ip(),
                    link.gateway
                )
            }
            Ok(Err(err)) => last = format!("upnp_search_failed: {err}"),
            Err(_) => last = "upnp_search_timeout".to_string(),
        }
    }
    Err(last.into())
}

async fn upnp_acquire(link: &Link) -> Result<Lease> {
    let gateway = upnp_gateway(link).await?;
    // The address first: a gateway that refuses GetExternalIPAddress would
    // otherwise leave a mapping behind on every attempt (one per renewal tick),
    // filling its table while this daemon publishes nothing at all.
    let external_ip = tokio::time::timeout(REQUEST_TIMEOUT, gateway.get_external_ip())
        .await
        .map_err(|_| "upnp_address_timeout")?
        .map_err(|err| format!("upnp_external_address_failed: {err}"))?;
    let IpAddr::V4(external_ip) = external_ip else {
        return Err("upnp_external_address_not_ipv4".into());
    };
    let external_port = tokio::time::timeout(
        REQUEST_TIMEOUT,
        gateway.add_any_port(
            igd_next::PortMappingProtocol::UDP,
            SocketAddr::new(IpAddr::V4(link.source), link.local_port.get()),
            UPNP_LIFETIME,
            UPNP_DESCRIPTION,
        ),
    )
    .await
    .map_err(|_| "upnp_mapping_timeout")?
    .map_err(|err| format!("upnp_add_any_port_failed: {err}"))?;
    let lifetime = Duration::from_secs(UPNP_LIFETIME.into());
    Ok(Lease {
        link: *link,
        protocol: Protocol::Upnp,
        external: SocketAddrV4::new(external_ip, external_port),
        lifetime,
        expires_at: Instant::now() + lifetime,
        due_at: Instant::now() + renew_after(lifetime).unwrap_or(MIN_RENEW),
    })
}

/// UPnP 的续租就是再写一次同一条映射: 外端口固定成我们持有的那个, 网关保留它
/// 就是同一份租约。写不进去就是证不出还持有 —— 这里拿不到一个"换了端口"的答复,
/// 所以 UPnP 只会给出 `Held` 或一个错误。
async fn upnp_renew(held: &Lease) -> Result<Renewal> {
    let gateway = match upnp_gateway(&held.link).await {
        Ok(gateway) => gateway,
        Err(_) => return Ok(Renewal::Unreachable),
    };
    let written = tokio::time::timeout(
        REQUEST_TIMEOUT,
        gateway.add_port(
            igd_next::PortMappingProtocol::UDP,
            held.external.port(),
            SocketAddr::new(IpAddr::V4(held.link.source), held.link.local_port.get()),
            UPNP_LIFETIME,
            UPNP_DESCRIPTION,
        ),
    )
    .await
    .map_err(|_| "upnp_mapping_timeout")?;
    if written.is_err() {
        // Re-adding the port we hold is an upsert of our own entry, so a failure
        // here says nothing about whether the entry is still ours: withdraw the
        // candidate and ask again rather than claiming a release.
        return Ok(Renewal::Unreachable);
    }
    let lifetime = Duration::from_secs(UPNP_LIFETIME.into());
    Ok(Renewal::Held(Lease {
        lifetime,
        expires_at: Instant::now() + lifetime,
        due_at: Instant::now() + renew_after(lifetime).unwrap_or(MIN_RENEW),
        ..held.clone()
    }))
}

/// 零时长请求: 只按内网口发, 所以删不掉别人的映射。
async fn nat_pmp_release(held: &Lease) -> Result<ReleaseFact> {
    let socket = match control_socket(&held.link).await {
        Ok(socket) => socket,
        // 源地址已经不在本机: 这条 link 不再属于我们, 包发不出去。
        Err(_) => return Ok(ReleaseFact::ExpiryBound),
    };
    socket
        .send(&nat_pmp_request(held.link.local_port, 0, 0))
        .await?;
    Ok(ReleaseFact::Sent)
}

/// 申请: 先走 NAT-PMP, 它只从 link 自己的源地址发出、只发给 link 自己的网关,
/// 而且拿到的租约将来能按归属归还。网关不讲 NAT-PMP 时才退回 UPnP。
pub(crate) async fn acquire(link: &Link) -> Result<Lease> {
    let nat_pmp = nat_pmp_acquire(link).await;
    match nat_pmp {
        Ok(lease) => Ok(lease),
        Err(nat_pmp_err) => upnp_acquire(link)
            .await
            .map_err(|upnp_err| format!("{nat_pmp_err}; {upnp_err}").into()),
    }
}

/// 现在这个 link 看到的 WAN 地址。与租约寿命**解耦**: 地址可以在端口不变的情况下
/// 变化 (PPPoE / CGNAT 重租), 而只有重新问一次才看得见。续租时顺带拿到的答案不够 ——
/// 续租本身按半个寿命才发生一次, 那会把暴露窗口拉到一个小时。
pub(crate) async fn external_address(link: &Link, protocol: Protocol) -> Result<Option<Ipv4Addr>> {
    match protocol {
        Protocol::NatPmp => nat_pmp_external_address(link).await,
        Protocol::Upnp => {
            let Ok(gateway) = upnp_gateway(link).await else {
                return Ok(None);
            };
            let ip = tokio::time::timeout(REQUEST_TIMEOUT, gateway.get_external_ip())
                .await
                .map_err(|_| "upnp_address_timeout")?
                .map_err(|err| format!("upnp_external_address_failed: {err}"))?;
            Ok(match ip {
                IpAddr::V4(ip) => Some(ip),
                IpAddr::V6(_) => None,
            })
        }
    }
}

pub(crate) async fn renew(held: &Lease) -> Result<Renewal> {
    match held.protocol {
        Protocol::NatPmp => nat_pmp_renew(held).await,
        Protocol::Upnp => upnp_renew(held).await,
    }
}

pub(crate) async fn release(held: &Lease) -> Result<ReleaseFact> {
    match held.protocol {
        Protocol::NatPmp => nat_pmp_release(held).await,
        // UPnP 的删除只带协议与外端口, 没有归属条件: 不发。这条映射自己到期,
        // 上限是 UPNP_LIFETIME。
        Protocol::Upnp => Ok(ReleaseFact::Unowned),
    }
}
