//! What the directory accepts as a registration, and why it refuses the rest.
//!
//! One name has one owner and one relay; the IP candidates are whatever the
//! daemon currently binds, including every interface a wildcard socket covers.

use super::*;
use iroh::SecretKey;
use std::collections::HashMap;

fn endpoint_id(byte: u8) -> EndpointId {
    SecretKey::from_bytes(&[byte; 32]).public()
}

fn relay_url() -> RelayUrl {
    "https://10.21.0.1:7001".parse().expect("relay url")
}

fn registry(owner: EndpointId) -> Registry {
    Registry {
        owners: HashMap::from([("lab/daemon".into(), owner)]),
        readers: vec![endpoint_id(9)],
        leases: HashMap::new(),
        relay: relay_url(),
        routable: true,
    }
}

fn register(
    registry: &mut Registry,
    peer: EndpointId,
    addrs: Vec<TransportAddr>,
) -> DirectoryReply {
    registry.request(
        peer,
        DirectoryRequest::Register {
            name: "lab/daemon".into(),
            addr: EndpointAddr::from_parts(peer, addrs),
        },
    )
}

fn ip(addr: &str) -> TransportAddr {
    TransportAddr::Ip(addr.parse().expect("socket address"))
}

#[test]
fn a_registration_carries_every_interface_the_daemon_binds() {
    let owner = endpoint_id(2);
    let mut registry = registry(owner);
    let reply = register(
        &mut registry,
        owner,
        vec![
            ip("10.42.0.2:7000"),
            ip("10.43.0.2:7000"),
            TransportAddr::Relay(relay_url()),
        ],
    );
    assert!(matches!(reply, DirectoryReply::Registered));
    let lookup = registry.request(
        endpoint_id(9),
        DirectoryRequest::Lookup {
            name: "lab/daemon".into(),
        },
    );
    let DirectoryReply::Found { addr } = lookup else {
        panic!("a registered daemon has to resolve");
    };
    let ips = addr.ip_addrs().count();
    assert_eq!(ips, 2, "every advertised interface survives the round trip");
    assert_eq!(addr.relay_urls().count(), 1);
}

#[test]
fn a_routable_registration_never_carries_loopback() {
    let owner = endpoint_id(2);
    let mut loopback = registry(owner);
    let denied = register(
        &mut loopback,
        owner,
        vec![
            ip("10.42.0.2:7000"),
            ip("127.0.0.1:7000"),
            TransportAddr::Relay(relay_url()),
        ],
    );
    assert!(
        matches!(denied, DirectoryReply::Rejected { ref reason } if reason == "iroh_registration_denied"),
        "a peer dialling 127.0.0.1 only reaches itself"
    );

    let mut loopback_profile = registry(owner);
    loopback_profile.routable = false;
    let accepted = register(
        &mut loopback_profile,
        owner,
        vec![ip("127.0.0.1:7000"), TransportAddr::Relay(relay_url())],
    );
    assert!(
        matches!(accepted, DirectoryReply::Registered),
        "a loopback profile still registers its loopback socket"
    );
}

#[test]
fn a_registration_needs_an_address_a_matching_relay_and_its_owner() {
    let owner = endpoint_id(2);

    let mut no_ip = registry(owner);
    let denied = register(&mut no_ip, owner, vec![TransportAddr::Relay(relay_url())]);
    assert!(
        matches!(denied, DirectoryReply::Rejected { ref reason } if reason == "iroh_registration_denied")
    );

    let mut wildcard = registry(owner);
    let denied = register(
        &mut wildcard,
        owner,
        vec![ip("0.0.0.0:7000"), TransportAddr::Relay(relay_url())],
    );
    assert!(
        matches!(denied, DirectoryReply::Rejected { ref reason } if reason == "iroh_registration_denied"),
        "an unspecified address is not a candidate"
    );

    let mut wrong_relay = registry(owner);
    let denied = register(
        &mut wrong_relay,
        owner,
        vec![
            ip("10.42.0.2:7000"),
            TransportAddr::Relay("https://10.21.0.9:7001".parse().expect("relay url")),
        ],
    );
    assert!(
        matches!(denied, DirectoryReply::Rejected { ref reason } if reason == "iroh_registration_denied"),
        "a relay that is not the configured one cannot carry the name"
    );

    let stranger = endpoint_id(4);
    let mut not_owner = registry(owner);
    let denied = register(
        &mut not_owner,
        stranger,
        vec![ip("10.42.0.9:7000"), TransportAddr::Relay(relay_url())],
    );
    assert!(
        matches!(denied, DirectoryReply::Rejected { ref reason } if reason == "iroh_registration_denied"),
        "a name has exactly one owner"
    );
    let still_owner = register(
        &mut not_owner,
        owner,
        vec![ip("10.42.0.2:7000"), TransportAddr::Relay(relay_url())],
    );
    assert!(matches!(still_owner, DirectoryReply::Registered));
}

#[test]
fn a_registry_declared_on_another_relay_still_pins_the_one_registration_carries() {
    // A daemon behind NAT publishes a public relay as its lane, so the rendezvous
    // has to expect that relay rather than the one it advertises itself. The check
    // is unchanged: the registration must carry exactly that relay.
    let owner = endpoint_id(2);
    let public: RelayUrl = "https://use1-1.relay.n0.iroh.link.:443".parse().unwrap();
    let base = registry(owner);
    let mut directory = Registry {
        relay: public.clone(),
        ..base
    };

    let accepted = register(
        &mut directory,
        owner,
        vec![ip("10.42.0.2:7000"), TransportAddr::Relay(public.clone())],
    );
    assert!(matches!(accepted, DirectoryReply::Registered));

    let mut directory = Registry {
        relay: public.clone(),
        ..registry(owner)
    };
    let denied = register(
        &mut directory,
        owner,
        vec![ip("10.42.0.2:7000"), TransportAddr::Relay(relay_url())],
    );
    let DirectoryReply::Rejected { reason } = denied else {
        panic!("a registration on another relay must be refused");
    };
    assert_eq!(reason, "iroh_registration_denied");
    println!("registry: the declared relay is expected, and nothing else is accepted");
}

#[tokio::test]
async fn receiver_updates_the_directory_when_the_mapped_candidate_changes() {
    let receiver_key = SecretKey::generate();
    let directory_key = SecretKey::generate();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let fallback: SocketAddr = "10.42.0.2:7000".parse().unwrap();
    let data = Endpoint::builder(presets::Minimal)
        .secret_key(receiver_key.clone())
        .clear_ip_transports()
        .relay_mode(RelayMode::Disabled)
        .portmapper_config(PortmapperConfig::Disabled)
        .external_addr(fallback)
        .bind_addr(bind)
        .unwrap()
        .bind()
        .await
        .unwrap();
    let server = directory_endpoint(directory_key, Some(bind), None, true)
        .await
        .unwrap();
    let dial = DirectoryDial {
        addr: server.addr(),
        relay: None,
    };
    let directory = directory_endpoint(receiver_key.clone(), Some(bind), None, true)
        .await
        .unwrap();
    let cfg: DaemonConfig = serde_json::from_value(serde_json::json!({
        "key_file": "receiver.key",
        "name": "lab/daemon",
        "directory": { "id": server.id() },
        "allow": [endpoint_id(9)],
        "relay": { "url": relay_url(), "qad_port": 7002, "root_cert": "relay.pem" },
        "routable": true,
        "gateway_port_mapping": true,
    }))
    .unwrap();

    let (looked_up, mut lookup) = watch::channel(None);
    let server_task = tokio::spawn({
        let server = server.clone();
        async move {
            let mut registry = registry(receiver_key.public());
            loop {
                let conn = server.accept().await.unwrap().await.unwrap();
                let (mut send, mut read) = conn.accept_bi().await.unwrap();
                let request = frame_get(&mut read).await.unwrap();
                let reply = registry.request(conn.remote_id(), request);
                let lookup = registry.request(
                    endpoint_id(9),
                    DirectoryRequest::Lookup {
                        name: "lab/daemon".into(),
                    },
                );
                if let DirectoryReply::Found { addr } = lookup {
                    looked_up.send_replace(Some(addr));
                }
                frame_put(&mut send, &reply).await.unwrap();
                send.stopped().await.unwrap();
            }
        }
    });
    let deadline = super::register(
        &directory,
        &dial,
        &cfg,
        data.addr(),
        None,
        DIRECTORY_CONNECT,
    )
    .await
    .unwrap();
    assert_eq!(
        lookup
            .borrow_and_update()
            .as_ref()
            .unwrap()
            .ip_addrs()
            .copied()
            .collect::<Vec<_>>(),
        [fallback]
    );

    let (lease, addr) = watch::channel(None);
    let mapping = ReceiverMapping {
        client: portmapper::Client::default(),
        addr,
        bind: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7000),
        port: NonZeroU16::new(7000).unwrap(),
        gateway: None,
    };
    let (stop, stopped) = oneshot::channel();
    let renewal = tokio::spawn(renew_registration(
        directory.clone(),
        dial,
        cfg,
        data.clone(),
        Arc::new(Mutex::new(deadline)),
        Some(mapping),
        stopped,
    ));
    for external in [Some("198.51.100.1:64001"), Some("198.51.100.1:64002"), None] {
        let external = external.map(|addr| addr.parse::<SocketAddrV4>().unwrap());
        lease.send(external).unwrap();
        timeout(RENEW / 2, lookup.changed()).await.unwrap().unwrap();
        let current = lookup.borrow_and_update();
        let current = current.as_ref().unwrap();
        let expected = std::iter::once(fallback).chain(external.map(SocketAddr::V4));
        assert!(current.ip_addrs().copied().eq(expected));
        assert!(current.relay_urls().eq([&relay_url()]));
    }
    stop.send(()).unwrap();
    renewal.await.unwrap();
    server_task.abort();
    directory.close().await;
    data.close().await;
    server.close().await;
}
