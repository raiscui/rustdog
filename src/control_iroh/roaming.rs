use std::{
    net::{Ipv4Addr, SocketAddr},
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
    sync::{oneshot, watch},
    time::timeout,
};
use tokio_rustls::TlsConnector;

use super::{
    candidate_ok, log_daemon_registered, register, registration_budget, DaemonConfig,
    DaemonEndpointFactory, DirectoryDial, DirectoryRejection, RegistrationSequence, Result, IO,
    LEASE, RENEW,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceRoute {
    ip: Ipv4Addr,
    relay: SocketAddr,
}

pub(super) async fn run(
    factory: DaemonEndpointFactory,
    dial: DirectoryDial,
    cfg: DaemonConfig,
    expires: Arc<Mutex<Instant>>,
    mut sequence: RegistrationSequence,
    publisher: watch::Sender<Option<Endpoint>>,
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
        let (directory, data) = match factory.bind((ip, 0).into()).await {
            Ok(endpoints) => endpoints,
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
        publisher.send_replace(Some(data.clone()));
        let reassess = async {
            let mut retry = None;
            let mut failed = None;
            loop {
                let observed = tokio::select! {
                    changed = state.updated() => { dns.reset(); changed? }
                    _ = tokio::time::sleep(retry.unwrap_or(RENEW)), if retry.is_some() => state.get(),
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
                        if reaches_relay(&tls, &server_name, ip, next.relay).await {
                            failed = None;
                            retry = Some(LEASE);
                        } else if failed == Some(next)
                            && reaches_relay(&tls, &server_name, next.ip, next.relay).await
                        {
                            log::info!("iroh network relay unreachable from old source={ip}");
                            return Ok(selected);
                        } else {
                            failed = Some(next);
                            retry = Some(RENEW);
                        }
                    }
                    None if !assigned => return Ok(None),
                    _ => {
                        failed = None;
                        retry = selected.is_none().then_some(RENEW);
                    }
                }
            }
        };
        let next = tokio::select! {
            _ = &mut stop => Ok(None),
            changed = reassess => changed.map(Some),
            outcome = keep_registered(&directory, &data, &dial, &cfg, &expires, &mut sequence) => {
                outcome.map(|()| None)
            }
        };
        *expires.lock().unwrap() = Instant::now();
        publisher.send_replace(None);
        data.close().await;
        if !factory.shared {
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
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
        let relay = SocketAddr::new(dest, port);
        if socket.connect(relay).await.is_err() {
            continue;
        }
        if let Ok(SocketAddr::V4(local)) = socket.local_addr() {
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
    directory: &Endpoint,
    data: &Endpoint,
    dial: &DirectoryDial,
    cfg: &DaemonConfig,
    expires: &Mutex<Instant>,
    sequence: &mut RegistrationSequence,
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
            match register(
                directory,
                dial,
                cfg,
                data.addr(),
                None,
                Some(sequence.next()),
                registration_budget(expires),
            )
            .await
            {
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
