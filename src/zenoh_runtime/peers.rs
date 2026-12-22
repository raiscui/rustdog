use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tokio::task::JoinSet;
use zenoh::config::EndPoint;

use super::{
    lan_discovery::{self, parse_network_locator},
    session::{client_open_error, client_session_config, scout_peer_endpoints},
};
use crate::{
    config::DEFAULT_LAN_DISCOVERY_PORT,
    zenoh_identity::{
        build_alive_key, build_control_key, validate_daemon_name, validate_namespace, KEYEXPR_ROOT,
    },
};

const DISCOVERY_WINDOW: Duration = Duration::from_secs(3);
const QUERY_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_IN_FLIGHT: usize = 64;

#[derive(Default, Serialize)]
pub(crate) struct Peer {
    namespace: String,
    name: String,
    build: Option<String>,
    pub(crate) address: Option<IpAddr>,
    pub(crate) last_seen: u64,
    pub(crate) entry_points: BTreeSet<String>,
    relay: Option<String>,
    #[serde(skip)]
    probe_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rtt_ms: Option<u64>,
}

type PeerList = BTreeMap<(String, String), Peer>;

#[derive(Default)]
pub(crate) struct Discovery {
    pub(crate) peers: PeerList,
    pub(crate) probed: bool,
}

pub(crate) fn run(
    entry_points: Vec<String>,
    subnet: Option<&str>,
    broadcast: bool,
    port: Option<u16>,
    active_probe: bool,
    json: bool,
) -> io::Result<()> {
    let lan_probe = broadcast || subnet.is_some();
    if port.is_some() && !lan_probe && !entry_points.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--port 只用于 UDP 身份发现，不能单独配合 --entry-point",
        ));
    }
    let mut endpoints = BTreeSet::new();
    for endpoint in entry_points {
        endpoint.parse::<EndPoint>().map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("无效的 --entry-point {endpoint}: {err}"),
            )
        })?;
        endpoints.insert(endpoint);
    }

    let Discovery { mut peers, probed } = if endpoints.is_empty() || lan_probe {
        discover(subnet, broadcast, port)?
    } else {
        Discovery::default()
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    runtime.block_on(query_endpoints(endpoints, &mut peers, active_probe))?;
    let mut peers = peers.into_values().collect::<Vec<_>>();
    if active_probe {
        runtime.block_on(ping_peers(&mut peers))?;
    }
    let no_reply = probed && peers.is_empty();
    if json {
        if no_reply {
            eprintln!("UDP 身份探测无人应答");
        }
        println!("{}", serde_json::to_string(&peers)?);
    } else if no_reply {
        println!("UDP 身份探测无人应答");
    } else {
        print_table(peers, active_probe);
    }
    Ok(())
}

pub(crate) fn discover(
    subnet: Option<&str>,
    broadcast: bool,
    port: Option<u16>,
) -> io::Result<Discovery> {
    let scouted_ips = if subnet.is_none() && !broadcast {
        scout_peer_endpoints(DISCOVERY_WINDOW)?
            .iter()
            .filter_map(|endpoint| match parse_network_locator(endpoint) {
                Some((_, SocketAddr::V4(address))) if is_probe_ip(address.ip()) => {
                    Some(*address.ip())
                }
                _ => None,
            })
            .collect::<BTreeSet<_>>()
    } else {
        BTreeSet::new()
    };
    let mut targets = subnet
        .map(subnet_hosts)
        .transpose()?
        .into_iter()
        .flatten()
        .chain(scouted_ips)
        .peekable();
    let udp_probe = broadcast || targets.peek().is_some();
    let mut peers = PeerList::new();
    if udp_probe {
        let port = port.unwrap_or(DEFAULT_LAN_DISCOVERY_PORT);
        for (source, identity) in lan_discovery::probe(targets, port, broadcast)? {
            if validate_daemon_name(&identity.name).is_err()
                || !is_concrete_namespace(&identity.namespace)
            {
                continue;
            }
            let source = IpAddr::V4(source);
            let peer = observe(
                &mut peers,
                (identity.namespace, identity.name),
                Some(source),
            );
            peer.build = Some(identity.build);
            peer.relay = identity.relay;
            peer.entry_points
                .extend(identity.zenoh_listen.iter().filter_map(|endpoint| {
                    let (protocol, address) = parse_network_locator(endpoint)?;
                    if address.port() == 0
                        || !(address.ip() == source || address.ip().is_unspecified())
                    {
                        return None;
                    }
                    Some(format!(
                        "{protocol}/{}",
                        SocketAddr::new(source, address.port())
                    ))
                }));
        }
    }
    Ok(Discovery {
        probed: udp_probe,
        peers,
    })
}

fn print_table(peers: Vec<Peer>, active_probe: bool) {
    if peers.is_empty() {
        println!("未发现 rdog daemon");
        return;
    }
    let rtt_header = if active_probe { "\tRTT_MS" } else { "" };
    println!("NAMESPACE\tNAME\tBUILD\tADDRESS\tLAST_SEEN\tENTRY_POINTS{rtt_header}");
    for peer in peers {
        let entries = peer.entry_points.into_iter().collect::<Vec<_>>().join(", ");
        let address = peer
            .address
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "-".into());
        let rtt = if active_probe {
            format!(
                "\t{}",
                peer.rtt_ms
                    .map(|rtt| rtt.to_string())
                    .unwrap_or_else(|| "-".into())
            )
        } else {
            String::new()
        };
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}{}",
            peer.namespace,
            peer.name,
            peer.build.as_deref().unwrap_or("-").escape_debug(),
            address,
            peer.last_seen,
            entries,
            rtt
        );
    }
}

fn observe(peers: &mut PeerList, identity: (String, String), address: Option<IpAddr>) -> &mut Peer {
    let peer = peers
        .entry(identity)
        .or_insert_with_key(|(namespace, name)| Peer {
            namespace: namespace.clone(),
            name: name.clone(),
            ..Peer::default()
        });
    peer.last_seen = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    peer.address = peer.address.or(address);
    peer
}

fn subnet_hosts(cidr: &str) -> io::Result<impl Iterator<Item = Ipv4Addr>> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "--subnet 需要 /22 到 /32 的 IPv4 CIDR, 例如 192.168.50.0/24",
        )
    };
    let (address, prefix) = cidr.split_once('/').ok_or_else(invalid)?;
    let address = address.parse::<Ipv4Addr>().map_err(|_| invalid())?;
    let prefix = prefix.parse::<u32>().map_err(|_| invalid())?;
    if !(22..=32).contains(&prefix) {
        return Err(invalid());
    }
    let host_mask = u32::MAX.checked_shr(prefix).unwrap_or(0);
    let network = u32::from(address) & !host_mask;
    let broadcast = network | host_mask;
    let skip_boundary = u32::from(prefix < 31);
    Ok((network + skip_boundary..=broadcast - skip_boundary)
        .map(Ipv4Addr::from)
        .filter(is_probe_ip))
}

fn is_probe_ip(ip: &Ipv4Addr) -> bool {
    !ip.is_multicast() && !ip.is_broadcast() && !ip.is_unspecified()
}

async fn query_endpoints(
    endpoints: BTreeSet<String>,
    peers: &mut PeerList,
    active_probe: bool,
) -> io::Result<()> {
    let mut endpoints = endpoints.into_iter();
    let mut pending = JoinSet::new();
    let mut probe_failure = None;
    loop {
        while pending.len() < MAX_IN_FLIGHT {
            let Some(endpoint) = endpoints.next() else {
                break;
            };
            pending.spawn(async move {
                let result = query_endpoint(&endpoint, active_probe).await;
                (endpoint, result)
            });
        }
        let Some(result) = pending.join_next().await else {
            break;
        };
        let (endpoint, result) = result.map_err(io::Error::other)?;
        match result {
            Ok(identities) => {
                let address = parse_network_locator(&endpoint).map(|(_, address)| address.ip());
                for identity in identities {
                    let peer = observe(peers, identity, address);
                    peer.entry_points.insert(endpoint.clone());
                    peer.probe_endpoint.get_or_insert_with(|| endpoint.clone());
                }
            }
            Err(err) if active_probe && probe_failure.is_none() => {
                probe_failure = Some(io::Error::new(
                    err.kind(),
                    format!("Zenoh {endpoint}: {err}"),
                ));
            }
            Err(err) => eprintln!("Zenoh {endpoint}: {err}"),
        }
    }
    if let Some(err) = probe_failure {
        if peers.values().all(|peer| peer.probe_endpoint.is_none()) {
            return Err(err);
        }
        eprintln!("{err}");
    }
    Ok(())
}

async fn open_session(endpoint: &str, active_probe: bool) -> io::Result<zenoh::Session> {
    let mut config = client_session_config(&[endpoint.to_owned()])?;
    for (key, value) in [
        ("scouting/multicast/enabled", "false".to_owned()),
        (
            "connect/timeout_ms",
            DISCOVERY_WINDOW.as_millis().to_string(),
        ),
        ("connect/retry", r#"{"period_init_ms":0}"#.to_owned()),
    ] {
        config
            .insert_json5(key, &value)
            .map_err(|err| io::Error::other(format!("Zenoh {key}: {err}")))?;
    }
    zenoh::open(config).await.map_err(|err| {
        if !active_probe {
            return client_open_error(err);
        }
        io::Error::other(format!(
            "{err}\n连接超时或不可达时, 请核对监听入口和网络。\n\
             若日志显示握手被拒, 常见原因是两端 auth.toml 不是同一组, 也可能是目标未准入。\
             请通过安全渠道把目标机的 auth.toml 放到客户端隔离 HOME 的 .rdog/ 下 \
             (Windows 使用 USERPROFILE), 或使用与目标相同的 RDOG_AUTH_USER / RDOG_AUTH_PASSWORD。"
        ))
    })
}

async fn query_endpoint(endpoint: &str, active_probe: bool) -> io::Result<Vec<(String, String)>> {
    let session = open_session(endpoint, active_probe).await?;
    let replies = session
        .liveliness()
        .get(format!("{KEYEXPR_ROOT}/*/daemon/*/member/*/alive"))
        .timeout(QUERY_TIMEOUT)
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    let mut identities = Vec::new();
    while let Ok(reply) = replies.recv_async().await {
        let Ok(sample) = reply.result() else {
            continue;
        };
        let key = sample.key_expr().as_str();
        let Some((scope, tail)) = key.rsplit_once("/daemon/") else {
            continue;
        };
        let Some((_, namespace)) = scope.split_once('/') else {
            continue;
        };
        let Some((name, _)) = tail.split_once('/') else {
            continue;
        };
        if validate_daemon_name(name).is_ok()
            && is_concrete_namespace(namespace)
            && build_alive_key(namespace, name) == key
        {
            identities.push((namespace.to_owned(), name.to_owned()));
        }
    }
    Ok(identities)
}

fn is_concrete_namespace(namespace: &str) -> bool {
    validate_namespace(namespace).is_ok()
        && !namespace.contains('*')
        && !namespace.chars().any(char::is_control)
}

async fn ping_peers(peers: &mut [Peer]) -> io::Result<()> {
    for batch in peers.chunks_mut(MAX_IN_FLIGHT) {
        let mut pending = JoinSet::new();
        for (index, peer) in batch.iter().enumerate() {
            let Some(endpoint) = peer.probe_endpoint.clone() else {
                continue;
            };
            let key = build_control_key(&peer.namespace, &peer.name);
            pending.spawn(async move { (index, ping_peer(&endpoint, key).await) });
        }
        while let Some(result) = pending.join_next().await {
            let (index, outcome) = result.map_err(io::Error::other)?;
            let peer = &mut batch[index];
            match outcome {
                Ok((rtt_ms, build)) => {
                    peer.rtt_ms = Some(rtt_ms);
                    peer.build = build.or(peer.build.take());
                }
                Err(err) => eprintln!("Zenoh @ping {}/{}: {err}", peer.namespace, peer.name),
            }
        }
    }
    Ok(())
}

async fn ping_peer(endpoint: &str, control_key: String) -> io::Result<(u64, Option<String>)> {
    let session = open_session(endpoint, true).await?;
    let started = Instant::now();
    let replies = session
        .get(control_key)
        .payload("@ping")
        .timeout(QUERY_TIMEOUT)
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    while let Ok(reply) = replies.recv_async().await {
        let Ok(sample) = reply.result() else {
            continue;
        };
        let Ok(payload) = sample.payload().try_to_string() else {
            continue;
        };
        let Some(body) = payload.strip_prefix("@response ") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(body.trim_end()) else {
            continue;
        };
        if value["pong"].as_bool() == Some(true) {
            let rtt_ms = started.elapsed().as_millis() as u64;
            let build = value["build"].as_str().map(str::to_owned);
            return Ok((rtt_ms, build));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "没收到 @ping 的 pong",
    ))
}
