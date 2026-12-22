use super::{
    bind_addr, connect_with_path, direct_ping_probe, exchange_ping, identity, profile,
    query_directory, relay_client_lock, runtime, ClientConfig, DirectoryDial, DirectoryEntry,
    DirectoryRejection, DirectoryReply, DirectoryRequest, EndpointAddr, PathClass, PingReply,
    RelayUrl, Result, Route, SecretKey, TransportAddr, LEASE,
};
use serde::Serialize;
use std::{
    net::SocketAddr,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

mod cache;

#[derive(Serialize)]
pub(crate) struct Peer {
    #[serde(flatten)]
    entry: DirectoryEntry,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe: Option<Probe>,
}

impl Peer {
    pub(crate) fn name(&self) -> &str {
        &self.entry.name
    }

    pub(crate) fn relay(&self) -> &RelayUrl {
        &self.entry.relay
    }

    pub(crate) fn lease_remaining_ms(&self) -> u64 {
        self.entry.lease_remaining_ms
    }

    pub(crate) fn candidates(&self) -> &[SocketAddr] {
        &self.entry.candidates
    }

    pub(crate) fn probe_summary(&self) -> String {
        match &self.probe {
            Some(probe) => match probe.rtt_ms {
                Some(ms) => format!("{} {ms:.3}ms", probe.path),
                None => format!(
                    "unknown ({})",
                    probe.error.as_deref().unwrap_or("-").escape_debug()
                ),
            },
            None => "-".to_owned(),
        }
    }
}

pub(crate) struct DirectoryPeers {
    pub(crate) peers: Vec<Peer>,
    pub(crate) observed_at_unix_ms: Option<u64>,
    pub(crate) list_received_at_unix_ms: Option<u64>,
}

const CACHED_SOURCE: &str = "directory_cached";

#[derive(Serialize)]
struct CachedPeers<'a> {
    source: &'static str,
    observed_at_unix_ms: u64,
    peers: &'a [Peer],
}

#[derive(Serialize)]
struct Probe {
    path: &'static str,
    rtt_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl From<Result<PingReply>> for Probe {
    fn from(result: Result<PingReply>) -> Self {
        let unknown = PathClass::Unknown.as_str();
        match result {
            Ok(reply) => Self {
                path: match reply.path {
                    Some(path @ (Route::Direct | Route::Relay)) => path.label(),
                    _ => unknown,
                },
                rtt_ms: Some(reply.rtt.as_secs_f64() * 1_000.0),
                error: None,
            },
            Err(err) => Self {
                path: unknown,
                rtt_ms: None,
                error: Some(err.to_string()),
            },
        }
    }
}

pub(crate) fn run_peers(
    profile_path: &Path,
    url: Option<&str>,
    json: bool,
    probe: bool,
    cached: bool,
) -> Result<()> {
    let DirectoryPeers {
        peers,
        observed_at_unix_ms,
        ..
    } = collect_directory_peers(profile_path, url, probe, cached)?;
    match (json, observed_at_unix_ms) {
        (true, Some(observed_at_unix_ms)) => {
            let snapshot = CachedPeers {
                source: CACHED_SOURCE,
                observed_at_unix_ms,
                peers: &peers,
            };
            println!("{}", serde_json::to_string(&snapshot)?);
        }
        (true, None) => println!("{}", serde_json::to_string(&peers)?),
        (false, observed_at_unix_ms) => {
            if let Some(timestamp) = observed_at_unix_ms {
                println!("source={CACHED_SOURCE} observed_at_unix_ms={timestamp}");
            }
            print_table(&peers, probe);
        }
    }
    Ok(())
}

pub(crate) fn collect_directory_peers(
    profile_path: &Path,
    url: Option<&str>,
    probe: bool,
    cached: bool,
) -> Result<DirectoryPeers> {
    let cfg: ClientConfig = profile(profile_path)?;
    let (dial, url) = directory_for_url(&cfg, url)?;
    if cached {
        if probe {
            return Err("--cached cannot be used with --probe".into());
        }
        let reader = identity(&cfg.key_file)?.public();
        return cache::read(reader, &dial, cfg.routable)
            .map_err(|err| format!("iroh directory {url}: {err}").into());
    }
    let direct_budget = probe.then(|| cfg.ping_direct_budget()).transpose()?;
    let key = identity(&cfg.key_file)?;
    let bind = bind_addr(cfg.bind, cfg.routable)?;
    let runtime = runtime()?;
    let writer = match cache::Writer::open(key.public(), &dial, cfg.routable) {
        Ok(writer) => Some(writer),
        Err(err) => {
            log::warn!("iroh_peers_cache_unavailable: {err}");
            None
        }
    };
    let reply = runtime.block_on(query_directory(
        &cfg,
        &key,
        bind,
        &dial,
        DirectoryRequest::List,
        None,
    ));
    let (entries, received_at) = match reply {
        Ok((DirectoryReply::List { entries }, received_at)) => {
            if let Some(writer) = writer {
                if let Err(err) = writer.replace(&dial, cfg.routable, &entries) {
                    log::warn!("iroh_peers_cache_unavailable: {err}");
                }
            }
            (entries, received_at)
        }
        Err(err) => {
            if err.is::<DirectoryRejection>() {
                if let Some(writer) = writer {
                    if let Err(err) = writer.invalidate() {
                        log::warn!("iroh_peers_cache_unavailable: {err}");
                    }
                }
            }
            return Err(format!("iroh directory {url}: {err}").into());
        }
        Ok(_) => return Err(format!("iroh directory {url} did not return a peer list").into()),
    };
    let peers = runtime.block_on(async {
        let mut peers = Vec::with_capacity(entries.len());
        for entry in entries {
            let probe = if let Some(budget) = direct_budget {
                Some(probe_peer(&cfg, &key, bind, &entry, budget).await.into())
            } else {
                None
            };
            peers.push(Peer { entry, probe });
        }
        peers
    });
    let list_received_at_unix_ms = received_at
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|timestamp| timestamp.as_millis().try_into().ok());
    Ok(DirectoryPeers {
        peers,
        observed_at_unix_ms: None,
        list_received_at_unix_ms,
    })
}

fn directory_for_url(cfg: &ClientConfig, url: Option<&str>) -> Result<(DirectoryDial, String)> {
    let dial = cfg.directory.dial(cfg.routable)?;
    let (address, matches) = if let Some(relay) = &dial.relay {
        let matches =
            url.is_none_or(|url| url.parse::<RelayUrl>().is_ok_and(|url| url == relay.url));
        (relay.url.origin().ascii_serialization(), matches)
    } else {
        let address = format!(
            "iroh://{}",
            cfg.directory.addr.ok_or("missing directory address")?
        );
        let matches = url.is_none_or(|url| url == address);
        (address, matches)
    };
    if !matches {
        return Err("--directory does not match the directory address in --iroh-config".into());
    }
    Ok((dial, address))
}

async fn probe_peer(
    cfg: &ClientConfig,
    key: &SecretKey,
    bind: SocketAddr,
    entry: &DirectoryEntry,
    direct_budget: Duration,
) -> Result<PingReply> {
    let addr = EndpointAddr::from_parts(
        entry.endpoint_id,
        entry
            .candidates
            .iter()
            .copied()
            .map(TransportAddr::Ip)
            .chain([TransportAddr::Relay(entry.relay.clone())]),
    );
    let line = "@ping#1";
    let id = Some(1);
    if cfg.probe_direct_via_relay {
        let _relay_lock = relay_client_lock(key, &cfg.relay.url, false)?;
        let (reply, _) = direct_ping_probe(
            key.clone(),
            bind,
            &addr,
            cfg,
            direct_budget,
            line,
            id,
            |_| {},
        )
        .await?;
        return Ok(reply);
    }
    let (endpoint, conn, _, _relay_lock) =
        connect_with_path(key, Some(bind), &addr, cfg, direct_budget, false).await?;
    let reply = exchange_ping(&conn, cfg, line, id).await;
    endpoint.close().await;
    reply
}

fn print_table(peers: &[Peer], probe: bool) {
    let name_width = peers
        .iter()
        .map(|peer| peer.name().len())
        .max()
        .unwrap_or(0)
        .max(4);
    let relay_width = peers
        .iter()
        .map(|peer| peer.relay().to_string().len())
        .max()
        .unwrap_or(0)
        .max(5);
    print!(
        "{:<name_width$}  {:<11}  {:<relay_width$}  {:<14}",
        "NAME", "ENDPOINT ID", "RELAY", "REGISTERED AGE"
    );
    if probe {
        print!("  {:<7}  RTT (ms)", "PATH");
    }
    println!();
    for peer in peers {
        let age = LEASE.saturating_sub(Duration::from_millis(peer.lease_remaining_ms()));
        print!(
            "{:<name_width$}  {:<11}  {:<relay_width$}  {:<14}",
            peer.name(),
            peer.entry.endpoint_id.fmt_short().to_string(),
            peer.relay().to_string(),
            format!("{:.1}s", age.as_secs_f64()),
        );
        if let Some(probe) = &peer.probe {
            let rtt = probe
                .rtt_ms
                .map_or_else(|| "-".to_owned(), |ms| format!("{ms:.3}"));
            print!("  {:<7}  {rtt}", probe.path);
            if let Some(error) = &probe.error {
                print!("  ({error})");
            }
        }
        println!();
    }
}
