use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tokio::task::JoinSet;
use tracing::instrument::WithSubscriber;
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
struct Peer {
    namespace: String,
    name: String,
    build: Option<String>,
    address: Option<IpAddr>,
    last_seen: u64,
    entry_points: BTreeSet<String>,
    relay: Option<String>,
    #[serde(skip)]
    probe_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rtt_ms: Option<u64>,
}

type PeerList = BTreeMap<(String, String), Peer>;

pub(crate) fn run(
    entry_points: Vec<String>,
    subnet: Option<&str>,
    broadcast: bool,
    port: Option<u16>,
    active_probe: bool,
    json: bool,
) -> io::Result<()> {
    let lan_probe = broadcast || subnet.is_some();
    if port.is_some() && !lan_probe {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--port 需要 --broadcast 或 --subnet",
        ));
    }
    let mut endpoints = BTreeMap::new();
    if entry_points.is_empty() && !lan_probe {
        endpoints.extend(
            scout_peer_endpoints(DISCOVERY_WINDOW)?
                .into_iter()
                .map(|endpoint| (endpoint, false)),
        );
    }
    for endpoint in entry_points {
        endpoint.parse::<EndPoint>().map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("无效的 --entry-point {endpoint}: {err}"),
            )
        })?;
        endpoints.insert(endpoint, true);
    }

    let mut peers = PeerList::new();
    if lan_probe {
        let targets = subnet.map(subnet_hosts).transpose()?.into_iter().flatten();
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
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    runtime.block_on(query_endpoints(endpoints, &mut peers))?;
    let mut peers = peers.into_values().collect::<Vec<_>>();
    if active_probe {
        runtime.block_on(ping_peers(&mut peers))?;
    }
    if json {
        println!("{}", serde_json::to_string(&peers)?);
    } else {
        print_table(peers, active_probe);
    }
    Ok(())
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
        .filter(|ip| !ip.is_multicast() && !ip.is_broadcast() && !ip.is_unspecified()))
}

async fn query_endpoints(
    endpoints: BTreeMap<String, bool>,
    peers: &mut PeerList,
) -> io::Result<()> {
    let mut endpoints = endpoints.into_iter();
    let mut pending = JoinSet::new();
    let mut queried = false;
    let mut scout_query_failure = None;
    loop {
        while pending.len() < MAX_IN_FLIGHT {
            let Some((endpoint, explicit)) = endpoints.next() else {
                break;
            };
            pending.spawn(async move {
                let probe = query_endpoint(&endpoint);
                let result = if explicit {
                    probe.await
                } else {
                    probe
                        .with_subscriber(tracing::subscriber::NoSubscriber::default())
                        .await
                };
                (endpoint, explicit, result)
            });
        }
        let Some(result) = pending.join_next().await else {
            break;
        };
        let (endpoint, explicit, result) = result.map_err(io::Error::other)?;
        match result {
            Ok(identities) => {
                queried = true;
                let address = parse_network_locator(&endpoint).map(|(_, address)| address.ip());
                for identity in identities {
                    let peer = observe(peers, identity, address);
                    peer.entry_points.insert(endpoint.clone());
                    if explicit {
                        peer.probe_endpoint.get_or_insert_with(|| endpoint.clone());
                    }
                }
            }
            Err(err) if explicit => eprintln!("Zenoh {endpoint}: {err}"),
            Err(err) => {
                log::debug!("Zenoh {endpoint}: {err}");
                scout_query_failure.get_or_insert((endpoint, err));
            }
        }
    }
    if !queried {
        if let Some((endpoint, err)) = scout_query_failure {
            return Err(io::Error::new(
                err.kind(),
                format!("Zenoh 发现失败，未能查询任何组播发现的路由器 (例如 {endpoint}: {err})"),
            ));
        }
    }
    Ok(())
}

async fn open_session(endpoint: &str) -> io::Result<zenoh::Session> {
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
    zenoh::open(config).await.map_err(client_open_error)
}

async fn query_endpoint(endpoint: &str) -> io::Result<Vec<(String, String)>> {
    let session = open_session(endpoint).await?;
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
    let session = open_session(endpoint).await?;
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
