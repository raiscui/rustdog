use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Instant,
};

use iroh::{
    dns::{DnsResolver, FallbackMode},
    endpoint::BindError,
    Endpoint, RelayUrl, Watcher as _,
};
use netwatch::netmon::Monitor;
use rustls::pki_types::ServerName;
use tokio::{
    net::{TcpSocket, UdpSocket},
    sync::{oneshot, watch, Notify},
    time::timeout,
};
use tokio_rustls::TlsConnector;

use super::{
    admission, candidate_ok, directory_endpoint, log_daemon_registered, register,
    registration_budget, require_active, Connection, DaemonConfig, DaemonEndpointFactory,
    DirectoryDial, DirectoryRejection, RegistrationSequence, Result, ServingEndpoint, IO, LEASE,
    RENEW,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceRoute {
    ip: Ipv4Addr,
    relay: SocketAddr,
}

pub(super) struct LongLanes {
    live: Mutex<Option<Vec<Arc<LaneUse>>>>,
    ended: Notify,
}

impl LongLanes {
    fn new() -> Self {
        Self {
            live: Mutex::new(Some(Vec::new())),
            ended: Notify::new(),
        }
    }

    fn has_live(&self) -> bool {
        self.live
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|lanes| lanes.iter().any(|lane| lane.is_live()))
    }

    fn retire_if_idle(&self) -> bool {
        let mut state = self.live.lock().unwrap();
        if state
            .as_ref()
            .is_some_and(|lanes| lanes.iter().any(|lane| lane.is_live()))
        {
            return false;
        }
        *state = None;
        true
    }
}

pub(super) struct LaneProtection {
    lanes: Arc<LongLanes>,
    connection: Arc<Connection>,
    admission: Arc<Mutex<admission::Admission>>,
    lease: String,
}

impl LaneProtection {
    pub(super) fn new(
        lanes: Arc<LongLanes>,
        connection: Arc<Connection>,
        admission: Arc<Mutex<admission::Admission>>,
        lease: String,
    ) -> Self {
        Self {
            lanes,
            connection,
            admission,
            lease,
        }
    }

    pub(super) fn enter(&self, bulk: bool) -> std::io::Result<LanePermit> {
        let entry = Arc::new(LaneUse {
            connection: self.connection.clone(),
            lease: bulk.then(|| (self.admission.clone(), self.lease.clone())),
        });
        self.lanes
            .live
            .lock()
            .unwrap()
            .as_mut()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "iroh endpoint is changing source",
                )
            })?
            .push(entry.clone());
        Ok(LanePermit {
            lanes: self.lanes.clone(),
            entry,
        })
    }
}

struct LaneUse {
    connection: Arc<Connection>,
    lease: Option<(Arc<Mutex<admission::Admission>>, String)>,
}

impl LaneUse {
    fn is_live(&self) -> bool {
        self.connection.close_reason().is_none()
            && self.lease.as_ref().is_none_or(|(admission, lease)| {
                require_active(admission, self.connection.remote_id(), lease).is_ok()
            })
    }
}

pub(super) struct LanePermit {
    lanes: Arc<LongLanes>,
    entry: Arc<LaneUse>,
}

impl Drop for LanePermit {
    fn drop(&mut self) {
        if let Some(live) = self.lanes.live.lock().unwrap().as_mut() {
            live.retain(|entry| !Arc::ptr_eq(entry, &self.entry));
        }
        self.lanes.ended.notify_one();
    }
}

pub(super) async fn run(
    factory: DaemonEndpointFactory,
    dial: DirectoryDial,
    cfg: DaemonConfig,
    expires: Arc<Mutex<Instant>>,
    mut sequence: RegistrationSequence,
    publisher: watch::Sender<Option<ServingEndpoint>>,
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    let monitor = Monitor::new().await?;
    let mut state = monitor.interface_state();
    let dns = DnsResolver::builder()
        .with_system_defaults()
        .with_fallback_mode(FallbackMode::Never)
        .build();
    let server_name = ServerName::try_from(
        cfg.relay
            .url
            .host_str()
            .ok_or("missing relay host")?
            .to_owned(),
    )?;
    let tls = TlsConnector::from(Arc::new(
        factory
            .transport
            .0
            .client_config(Arc::new(rustls::crypto::ring::default_provider()))?,
    ));
    let mut source = route_source(&cfg.relay.url, &dns, None).await;
    loop {
        let Some(SourceRoute { ip, .. }) = source else {
            log::info!("iroh network waiting for an IPv4 route to the configured relay");
            while source.is_none() {
                tokio::select! {
                    _ = &mut stop => return Ok(()),
                    changed = state.updated() => { changed?; dns.reset(); }
                    _ = tokio::time::sleep(RENEW) => {}
                }
                source = route_source(&cfg.relay.url, &dns, None).await;
            }
            continue;
        };
        let data = match factory.bind_data((ip, 0).into()).await {
            Ok(data) => data,
            Err(err)
                if matches!(
                    err.downcast_ref::<BindError>(),
                    Some(BindError::Sockets { .. })
                ) =>
            {
                log::info!("iroh network cannot bind selected source {ip}: {err}");
                tokio::select! {
                    _ = &mut stop => return Ok(()),
                    changed = state.updated() => { changed?; dns.reset(); }
                    _ = tokio::time::sleep(RENEW) => {}
                }
                source = route_source(&cfg.relay.url, &dns, None).await;
                continue;
            }
            Err(err) => return Err(err),
        };
        log::info!("iroh network bound source={ip}");
        let lanes = Arc::new(LongLanes::new());
        publisher.send_replace(Some(ServingEndpoint {
            data: data.clone(),
            lanes: Some(lanes.clone()),
        }));
        let reassess = async {
            let mut interval = LEASE;
            let mut deferred = false;
            loop {
                let observed = tokio::select! {
                    changed = state.updated() => { dns.reset(); changed? }
                    _ = lanes.ended.notified(), if deferred => state.get(),
                    _ = tokio::time::sleep(interval) => state.get(),
                };
                let selected = route_source(&cfg.relay.url, &dns, Some(ip)).await;
                let assigned = observed
                    .interfaces
                    .values()
                    .flat_map(|interface| interface.addrs())
                    .any(|prefix| prefix.addr() == ip);
                match selected {
                    Some(next) if next.ip != ip => {
                        if !assigned {
                            return Ok::<_, super::Error>(selected);
                        }
                        interval = RENEW;
                        if lanes.has_live() {
                            if !deferred {
                                log::info!("iroh network waiting for live lanes before replacing source={ip}");
                            }
                            deferred = true;
                            continue;
                        }
                        deferred = false;
                        if reaches_relay(&tls, &server_name, next.ip, next.relay).await
                            && route_source(&cfg.relay.url, &dns, Some(ip)).await == selected
                            && lanes.retire_if_idle()
                        {
                            return Ok(selected);
                        }
                    }
                    None if !assigned => return Ok(None),
                    _ => {
                        deferred = false;
                        interval = if selected.is_none() { RENEW } else { LEASE };
                    }
                }
            }
        };
        let mut direct_directory = None;
        let next = tokio::select! {
            _ = &mut stop => Ok(None),
            changed = reassess => changed.map(Some),
            outcome = keep_registered(
                &data, &factory, &dial, &cfg, &expires, &mut sequence, &mut direct_directory
            ) => {
                outcome.map(|()| None)
            }
        };
        *lanes.live.lock().unwrap() = None;
        *expires.lock().unwrap() = Instant::now();
        publisher.send_replace(None);
        data.close().await;
        if let Some((_, directory)) = direct_directory {
            directory.close().await;
        }
        let Some(next) = next? else {
            return Ok(());
        };
        source = next;
        log::info!(
            "iroh network retired source={ip} next={}",
            source
                .map(|route| route.ip.to_string())
                .as_deref()
                .unwrap_or("-")
        );
    }
}

async fn route_source(
    relay: &RelayUrl,
    dns: &DnsResolver,
    current: Option<Ipv4Addr>,
) -> Option<SourceRoute> {
    let port = relay.port_or_known_default()?;
    let destinations: Vec<_> = match relay.host()? {
        url::Host::Ipv4(ip) => vec![ip.into()],
        url::Host::Domain(host) => dns.lookup_ipv4(host, IO).await.ok()?.collect(),
        url::Host::Ipv6(_) => return None,
    };
    let mut selected = None;
    for dest in destinations {
        let relay = SocketAddr::new(dest, port);
        if let Ok(SocketAddr::V4(local)) = source_for(relay).await {
            if candidate_ok(local.into(), true).is_ok() {
                let route = SourceRoute {
                    ip: *local.ip(),
                    relay,
                };
                if current.is_none() || current == Some(route.ip) {
                    return Some(route);
                }
                selected.get_or_insert(route);
            }
        }
    }
    selected
}

async fn source_for(destination: SocketAddr) -> std::io::Result<SocketAddr> {
    let unspecified = if destination.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let socket = UdpSocket::bind(unspecified).await?;
    socket.connect(destination).await?;
    let mut local = socket.local_addr()?;
    local.set_port(0);
    Ok(local)
}

async fn reaches_relay(
    tls: &TlsConnector,
    server_name: &ServerName<'static>,
    source: Ipv4Addr,
    relay: SocketAddr,
) -> bool {
    timeout(IO, async {
        let socket = TcpSocket::new_v4()?;
        socket.bind((source, 0).into())?;
        let stream = socket.connect(relay).await?;
        tls.connect(server_name.clone(), stream).await?;
        Ok::<_, std::io::Error>(())
    })
    .await
    .is_ok_and(|result| result.is_ok())
}

async fn keep_registered(
    data: &Endpoint,
    factory: &DaemonEndpointFactory,
    dial: &DirectoryDial,
    cfg: &DaemonConfig,
    expires: &Mutex<Instant>,
    sequence: &mut RegistrationSequence,
    direct_directory: &mut Option<(SocketAddr, Endpoint)>,
) -> Result<()> {
    let mut auth = data.home_relay_status();
    let denied = async {
        let mut statuses = auth.get();
        loop {
            if let Some((status, reason)) = statuses
                .iter()
                .find_map(|status| status.auth_denied_reason().map(|reason| (status, reason)))
            {
                return Err(format!(
                    "iroh relay authentication denied: {} ({})",
                    status.url(),
                    reason
                )
                .into());
            }
            statuses = auth.updated().await?;
        }
    };
    let renew = async {
        data.online().await;
        let mut relay = data.home_relay_status();
        let mut working = false;
        let mut first = true;
        loop {
            let was_connected = relay.get().iter().any(|status| status.is_connected());
            let registered = async {
                let directory = directory_for_route(data, factory, dial, direct_directory).await?;
                register(
                    directory,
                    dial,
                    cfg,
                    data.addr(),
                    None,
                    Some(sequence.next()),
                    registration_budget(expires),
                )
                .await
            }
            .await;
            match registered {
                Ok(deadline) => {
                    *expires.lock().unwrap() = deadline;
                    if first {
                        log_daemon_registered(cfg);
                    } else if !working {
                        log::info!("iroh network directory registration restored");
                    }
                    working = true;
                }
                Err(err) if err.is::<DirectoryRejection>() => return Err(err),
                Err(err) => {
                    if first || working {
                        log::info!("iroh directory renewal failed: {err}");
                    } else {
                        log::debug!("iroh directory renewal failed: {err}");
                    }
                    working = false;
                }
            }
            first = false;
            let reconnected = async {
                let mut was_connected = was_connected;
                loop {
                    let now_connected = relay
                        .updated()
                        .await?
                        .iter()
                        .any(|status| status.is_connected());
                    if now_connected && !was_connected {
                        return Ok::<_, super::Error>(());
                    }
                    was_connected = now_connected;
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(RENEW) => {}
                reconnected = reconnected => { reconnected?; }
            }
        }
    };
    tokio::select! {
        result = denied => result,
        result = renew => result,
    }
}

async fn directory_for_route<'a>(
    data: &'a Endpoint,
    factory: &DaemonEndpointFactory,
    dial: &DirectoryDial,
    direct: &'a mut Option<(SocketAddr, Endpoint)>,
) -> Result<&'a Endpoint> {
    if dial.relay.is_some() {
        return Ok(data);
    }
    let destination = *dial
        .addr
        .ip_addrs()
        .next()
        .ok_or("missing direct directory address")?;
    let local = source_for(destination).await?;
    if direct.as_ref().is_none_or(|(bound, _)| *bound != local) {
        let endpoint =
            directory_endpoint(factory.key.clone(), Some(local), None, factory.routable).await?;
        if let Some((_, previous)) = direct.replace((local, endpoint)) {
            previous.close().await;
        }
    }
    Ok(&direct.as_ref().unwrap().1)
}
