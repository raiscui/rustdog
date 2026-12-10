use std::{
    collections::HashSet,
    io::{self, ErrorKind},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

const MAGIC: &[u8; 12] = b"rdog-peers/1";
const HEADER_LEN: usize = MAGIC.len() + 16;
const PACKET_BYTES: usize = 1024;
const SUBNET_WINDOW: Duration = Duration::from_millis(250);
const BROADCAST_WINDOW: Duration = Duration::from_secs(1);
const STOP_POLL: Duration = Duration::from_millis(100);

#[derive(Deserialize, Serialize)]
pub(super) struct Identity {
    pub namespace: String,
    pub name: String,
    pub build: String,
    pub zenoh_listen: Vec<String>,
    pub relay: Option<String>,
}

pub(crate) struct Responder {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Responder {
    pub(crate) fn start(
        listen: SocketAddrV4,
        namespace: &str,
        name: &str,
        zenoh_listen: &[String],
    ) -> io::Result<Self> {
        Self::start_with_socket(UdpSocket::bind(listen)?, namespace, name, zenoh_listen)
    }

    fn start_with_socket(
        socket: UdpSocket,
        namespace: &str,
        name: &str,
        zenoh_listen: &[String],
    ) -> io::Result<Self> {
        let mut endpoints = zenoh_listen
            .iter()
            .filter_map(|endpoint| {
                let (protocol, address) = parse_network_locator(endpoint)?;
                Some(format!("{protocol}/{address}"))
            })
            .collect::<Vec<_>>();
        endpoints.sort_unstable();
        endpoints.dedup();
        let identity = serde_json::to_vec(&Identity {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            build: crate::build_info::BUILD_SHA.to_owned(),
            zenoh_listen: endpoints,
            relay: None,
        })?;
        if HEADER_LEN + identity.len() > PACKET_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Zenoh LAN discovery identity exceeds packet limit",
            ));
        }
        socket.set_read_timeout(Some(STOP_POLL))?;

        let stop = Arc::new(AtomicBool::new(false));
        let handle = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("rdog-discovery".into())
            .spawn(move || {
                let mut request = [0; u16::MAX as usize];
                let mut reply = [0; PACKET_BYTES];
                reply[HEADER_LEN..HEADER_LEN + identity.len()].copy_from_slice(&identity);
                while !handle.load(Ordering::Relaxed) {
                    match socket.recv_from(&mut request) {
                        Ok((PACKET_BYTES, source)) if request.starts_with(MAGIC) => {
                            reply[..HEADER_LEN].copy_from_slice(&request[..HEADER_LEN]);
                            let _ = socket.send_to(&reply[..HEADER_LEN + identity.len()], source);
                        }
                        Ok(_) => (),
                        Err(err) if timeout(&err) || retry_receive(&err) => (),
                        Err(err) => {
                            log::warn!("Zenoh LAN discovery responder stopped: {err}");
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) fn probe(
    targets: impl IntoIterator<Item = Ipv4Addr>,
    port: u16,
    broadcast: bool,
) -> io::Result<Vec<(Ipv4Addr, Identity)>> {
    let targets = (!broadcast).then_some(targets);
    let destinations = broadcast
        .then_some(Ipv4Addr::BROADCAST)
        .into_iter()
        .chain(targets.into_iter().flatten());
    probe_targets(destinations, port, broadcast, |socket, bytes, target| {
        socket.send_to(bytes, target)
    })
}

fn probe_targets(
    targets: impl IntoIterator<Item = Ipv4Addr>,
    port: u16,
    broadcast: bool,
    send: impl Fn(&UdpSocket, &[u8], (Ipv4Addr, u16)) -> io::Result<usize>,
) -> io::Result<Vec<(Ipv4Addr, Identity)>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(broadcast)?;
    let mut request = [0; PACKET_BYTES];
    request[..MAGIC.len()].copy_from_slice(MAGIC);
    request[MAGIC.len()..HEADER_LEN].copy_from_slice(&rand::random::<[u8; 16]>());
    let mut sent = HashSet::new();
    let mut send_failure = None;
    for target in targets {
        match send(&socket, &request, (target, port)) {
            Ok(_) => {
                sent.insert(target);
            }
            Err(err) => {
                log::debug!("Zenoh LAN discovery {target}:{port}: {err}");
                send_failure.get_or_insert((target, err));
            }
        }
    }
    if sent.is_empty() {
        return match send_failure {
            Some((target, err)) => Err(io::Error::new(
                err.kind(),
                format!("Zenoh LAN discovery: 向 {target}:{port} 发送探测失败: {err}"),
            )),
            None => Ok(Vec::new()),
        };
    }

    let deadline = Instant::now()
        + if broadcast {
            BROADCAST_WINDOW
        } else {
            SUBNET_WINDOW
        };
    let mut packet = [0; u16::MAX as usize];
    let mut peers = Vec::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        socket.set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        match socket.recv_from(&mut packet) {
            Ok((len, SocketAddr::V4(source)))
                if (HEADER_LEN..=PACKET_BYTES).contains(&len)
                    && packet[..HEADER_LEN] == request[..HEADER_LEN]
                    && source.port() == port
                    && (broadcast || sent.contains(source.ip())) =>
            {
                if let Ok(identity) = serde_json::from_slice(&packet[HEADER_LEN..len]) {
                    peers.push((*source.ip(), identity));
                }
            }
            Ok(_) => (),
            Err(err) if retry_receive(&err) => (),
            Err(err) if timeout(&err) => break,
            Err(err) => return Err(err),
        }
    }
    Ok(peers)
}

pub(super) fn parse_network_locator(endpoint: &str) -> Option<(&str, SocketAddr)> {
    let (protocol, address) = endpoint.split_once('/')?;
    if !matches!(protocol, "udp" | "tcp" | "tls") {
        return None;
    }
    Some((protocol, address.split(['#', '?']).next()?.parse().ok()?))
}

fn timeout(err: &io::Error) -> bool {
    matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

fn retry_receive(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::Interrupted | ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start_fixture() -> (Responder, u16) {
        let listen = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
        let socket = UdpSocket::bind(listen).unwrap();
        let port = socket.local_addr().unwrap().port();
        let responder = Responder::start_with_socket(
            socket,
            "test",
            "fixture.test",
            &["udp/127.0.0.1:17460".to_owned()],
        )
        .unwrap();
        (responder, port)
    }

    #[test]
    fn broadcast_collects_responder_identities_without_a_host_broadcast_route() {
        let (_responder, port) = start_fixture();
        let peers = probe_targets(
            [Ipv4Addr::LOCALHOST],
            port,
            true,
            |socket, request, target| socket.send_to(request, target),
        )
        .unwrap();
        assert_eq!(peers.len(), 1);
        let (source, identity) = &peers[0];
        assert_eq!(*source, Ipv4Addr::LOCALHOST);
        assert_eq!(identity.namespace, "test");
        assert_eq!(identity.name, "fixture.test");
        assert_eq!(identity.build, crate::build_info::BUILD_SHA);
        assert_eq!(identity.zenoh_listen, ["udp/127.0.0.1:17460"]);
        assert!(identity.relay.is_none());
    }

    #[test]
    fn subnet_and_broadcast_still_discover_peers_after_a_destination_send_fails() {
        let unreachable = Ipv4Addr::new(192, 0, 2, 1);
        let (_responder, port) = start_fixture();
        for broadcast in [false, true] {
            let sent_bad = std::cell::Cell::new(false);
            let peers = probe_targets(
                [unreachable, Ipv4Addr::LOCALHOST],
                port,
                broadcast,
                |socket, request, target| {
                    if target.0 == unreachable {
                        sent_bad.set(true);
                        return Err(ErrorKind::HostUnreachable.into());
                    }
                    socket.send_to(request, target)
                },
            )
            .unwrap();
            assert!(sent_bad.get());
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].0, Ipv4Addr::LOCALHOST);
            assert_eq!(peers[0].1.name, "fixture.test");
        }
    }

    #[test]
    fn subnet_and_broadcast_distinguish_no_reply_from_total_send_failure() {
        let quiet = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = quiet.local_addr().unwrap().port();
        for broadcast in [false, true] {
            let targets = [Ipv4Addr::LOCALHOST];
            let peers = probe_targets(targets, port, broadcast, |socket, request, target| {
                socket.send_to(request, target)
            })
            .unwrap();
            assert!(peers.is_empty(), "broadcast={broadcast}");
            let result = probe_targets(targets, port, broadcast, |_, _, _| {
                Err(ErrorKind::HostUnreachable.into())
            });
            assert_eq!(
                result.err().map(|err| err.kind()),
                Some(ErrorKind::HostUnreachable),
                "broadcast={broadcast}"
            );
        }
    }
}
