use crate::{control_iroh::peers as directory, zenoh_runtime::peers as lan};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    thread,
};

#[derive(Debug, clap::Args)]
#[command(group(clap::ArgGroup::new("peers_probe_target").args(["entry_point", "iroh_config"])))]
pub struct PeersArgs {
    #[arg(
        long = "entry-point",
        help = "Query this Zenoh router directly (repeatable)"
    )]
    entry_point: Vec<String>,

    #[arg(
        long,
        conflicts_with = "broadcast",
        help = "Probe an IPv4 LAN CIDR (/22 or narrower) instead of multicast"
    )]
    subnet: Option<String>,

    #[arg(long, help = "Use an IPv4 LAN broadcast instead of multicast")]
    broadcast: bool,

    #[arg(long, value_parser = clap::value_parser!(u16).range(1..), help = "UDP identity port for LAN discovery")]
    port: Option<u16>,

    #[arg(
        long,
        requires = "iroh_config",
        help = "Check the directory URL against the iroh profile (HTTPS relay or iroh://IP:PORT)"
    )]
    directory: Option<String>,

    #[arg(
        long,
        help = "List the authenticated directory in this iroh client profile"
    )]
    iroh_config: Option<PathBuf>,

    #[arg(
        long,
        requires = "iroh_config",
        help = "Combine LAN observations and live directory leases by namespace/name"
    )]
    all: bool,

    #[arg(long, requires = "iroh_config", conflicts_with_all = ["probe", "all"], help = "Read the last authorized directory snapshot offline")]
    cached: bool,

    #[arg(
        long,
        requires = "peers_probe_target",
        help = "Ping live directory peers or explicit --entry-point routes, never UDP claims"
    )]
    probe: bool,

    #[arg(
        long,
        help = "Print JSON (live single-source array, --all or --cached object)"
    )]
    json: bool,
}

#[derive(Serialize)]
struct Row {
    name: String,
    sources: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lan: Option<lan::Peer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    directory: Option<directory::Peer>,
}

#[derive(Serialize)]
struct View {
    peers: Vec<Row>,
    errors: BTreeMap<&'static str, String>,
    directory_list_received_at_unix_ms: Option<u64>,
}

impl View {
    fn print(self, json: bool) -> Result<(), String> {
        if json {
            println!(
                "{}",
                serde_json::to_string(&self).map_err(|err| err.to_string())?
            );
        } else {
            print_table(&self.peers);
        }
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(self
                .errors
                .into_iter()
                .map(|(source, error)| format!("{source}: {error}"))
                .collect::<Vec<_>>()
                .join("; "))
        }
    }
}

impl PeersArgs {
    pub(crate) fn run(self) -> Result<(), String> {
        let Some(profile) = self.iroh_config.as_deref() else {
            return lan::run(
                self.entry_point,
                self.subnet.as_deref(),
                self.broadcast,
                self.port,
                self.probe,
                self.json,
            )
            .map_err(|err| err.to_string());
        };
        if self.all {
            return self.combined(profile).print(self.json);
        }
        if self.subnet.is_some() || self.broadcast || self.port.is_some() {
            return Err("LAN options with an iroh directory require --all".to_owned());
        }
        directory::run_peers(
            profile,
            self.directory.as_deref(),
            self.json,
            self.probe,
            self.cached,
        )
        .map_err(|err| err.to_string())
    }

    fn combined(&self, profile: &Path) -> View {
        let source = if self.broadcast {
            "broadcast"
        } else if self.subnet.is_some() {
            "subnet"
        } else {
            "scout"
        };
        let (lan, directory) = thread::scope(|scope| {
            let worker = thread::Builder::new().spawn_scoped(scope, || {
                lan::discover(self.subnet.as_deref(), self.broadcast, self.port)
            });
            let directory = directory::collect_directory_peers(
                profile,
                self.directory.as_deref(),
                self.probe,
                false,
            );
            let lan = worker.and_then(|worker| {
                worker
                    .join()
                    .map_err(|_| io::Error::other("LAN discovery worker panicked"))?
            });
            (lan, directory)
        });
        let mut rows = BTreeMap::new();
        let mut errors = BTreeMap::new();
        match lan {
            Ok(discovery) => {
                if discovery.probed && discovery.peers.is_empty() {
                    eprintln!("UDP 身份探测无人应答");
                }
                for ((namespace, daemon), peer) in discovery.peers {
                    let name = format!("{namespace}/{daemon}");
                    rows.insert(
                        name.clone(),
                        Row {
                            name,
                            sources: vec![source],
                            lan: Some(peer),
                            directory: None,
                        },
                    );
                }
            }
            Err(err) => {
                errors.insert("lan", err.to_string());
            }
        }
        let directory_list_received_at_unix_ms = match directory {
            Ok(list) => {
                for peer in list.peers {
                    let row = rows
                        .entry(peer.name().to_owned())
                        .or_insert_with_key(|name| Row {
                            name: name.clone(),
                            sources: Vec::new(),
                            lan: None,
                            directory: None,
                        });
                    row.sources.push("directory");
                    row.directory = Some(peer);
                }
                list.list_received_at_unix_ms
            }
            Err(err) => {
                errors.insert("directory", err.to_string());
                None
            }
        };
        View {
            peers: rows.into_values().collect(),
            errors,
            directory_list_received_at_unix_ms,
        }
    }
}

fn print_table(peers: &[Row]) {
    println!(
        "NAME\tSOURCES\tLAN_ENTRIES\tLAN_LAST_SEEN\tCANDIDATES\tRELAY\tLEASE_MS_AT_LIST\tDIRECTORY_PROBE"
    );
    for row in peers {
        let (entries, last_seen) = match &row.lan {
            Some(peer) => {
                let entries = if peer.entry_points.is_empty() {
                    peer.address.map_or_else(|| "-".into(), |ip| ip.to_string())
                } else {
                    peer.entry_points
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(",")
                };
                (entries, peer.last_seen.to_string())
            }
            None => ("-".into(), "-".into()),
        };
        print!(
            "{}\t{}\t{entries}\t{last_seen}",
            row.name.escape_debug(),
            row.sources.join(",")
        );
        if let Some(peer) = &row.directory {
            let candidates = peer
                .candidates()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            println!(
                "\t{candidates}\t{}\t{}\t{}",
                peer.relay(),
                peer.lease_remaining_ms(),
                peer.probe_summary()
            );
        } else {
            println!("\t-\t-\t-\t-");
        }
    }
}
