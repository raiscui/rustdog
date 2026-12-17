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
        generations: HashMap::new(),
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
            generation: None,
        },
    )
}

fn register_at(
    registry: &mut Registry,
    peer: EndpointId,
    generation: u64,
    addrs: Vec<TransportAddr>,
) -> DirectoryReply {
    registry.request(
        peer,
        DirectoryRequest::Register {
            name: "lab/daemon".into(),
            addr: EndpointAddr::from_parts(peer, addrs),
            generation: Some(generation),
        },
    )
}

fn lookup(registry: &mut Registry) -> EndpointAddr {
    let DirectoryReply::Found { addr } = registry.request(
        endpoint_id(9),
        DirectoryRequest::Lookup {
            name: "lab/daemon".into(),
        },
    ) else {
        panic!("the daemon stays registered");
    };
    addr
}

fn ip(addr: &str) -> TransportAddr {
    TransportAddr::Ip(addr.parse().expect("socket address"))
}

#[test]
fn expired_daemon_registers_again_without_extending_the_old_lease() {
    runtime().unwrap().block_on(async {
        let directory_key = SecretKey::generate();
        let daemon_key = SecretKey::generate();
        let bind = Some("127.0.0.1:0".parse().unwrap());
        let server = directory_endpoint(directory_key.clone(), bind, None, false)
            .await
            .unwrap();
        let daemon = directory_endpoint(daemon_key.clone(), bind, None, false)
            .await
            .unwrap();
        let cfg = DaemonConfig {
            key_file: PathBuf::new(),
            directory: Directory {
                id: directory_key.public(),
                addr: server.bound_sockets().into_iter().next(),
                via_relay: false,
                relay: None,
            },
            relay: Relay {
                url: "https://127.0.0.1:7443".parse().unwrap(),
                qad_port: 7443,
                root_cert: PathBuf::new(),
            },
            name: "lab/daemon".into(),
            allow: vec![],
            routable: false,
            gateway_port_mapping: false,
            bind: bind.map(DaemonBind::Socket),
            policy_file: None,
            probe_direct_via_relay: false,
            frame_timeout_ms: None,
        };
        let owner = daemon_key.public();
        let mut registry = registry(owner);
        registry.routable = false;
        registry.relay = cfg.relay.url.clone();
        let expired = Instant::now();
        registry
            .leases
            .insert(cfg.name.clone(), (daemon.addr(), expired));
        let expires = Arc::new(Mutex::new(expired));
        let list = |registry: &mut Registry| match registry
            .request(endpoint_id(9), DirectoryRequest::List)
        {
            DirectoryReply::List { entries } => entries,
            _ => panic!("authorized directory list"),
        };
        assert!(list(&mut registry).is_empty());

        let dial = cfg.directory.dial(cfg.routable).unwrap();
        let (_stop_tx, stop_rx) = oneshot::channel();
        let renewal = tokio::spawn(renew_registration(
            daemon.clone(),
            dial,
            cfg,
            daemon.clone(),
            expires.clone(),
            RegistrationSequence::start(),
            None,
            stop_rx,
        ));
        let registered = timeout(Duration::from_secs(4), async {
            let conn = server.accept().await.unwrap().await.unwrap();
            assert_eq!(conn.remote_id(), owner);
            let (mut send, mut read) = conn.accept_bi().await.unwrap();
            let req = frame_get(&mut read, MAX_DIRECTORY).await.unwrap();
            assert_eq!(*expires.lock().unwrap(), expired);
            let reply = registry.request(conn.remote_id(), req);
            assert!(matches!(reply, DirectoryReply::Registered));
            frame_put(&mut send, &reply, MAX_DIRECTORY).await.unwrap();
            while *expires.lock().unwrap() <= Instant::now() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        renewal.abort();
        let _ = renewal.await;
        daemon.close().await;
        server.close().await;
        registered.expect("an expired lease must get time for a fresh Register exchange");
        let entries = list(&mut registry);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].endpoint_id, owner);
        assert!(entries[0].lease_remaining_ms > 0);
    });
}

#[test]
fn directory_list_includes_every_live_registration() {
    let owner = endpoint_id(2);
    let mut registry = registry(owner);
    registry.owners.insert("lab/second".into(), endpoint_id(3));
    registry.owners.insert("lab/offline".into(), endpoint_id(4));
    registry.owners.insert("lab/expired".into(), endpoint_id(5));
    assert!(matches!(
        register_at(
            &mut registry,
            owner,
            7,
            vec![ip("10.42.0.2:7000"), TransportAddr::Relay(relay_url())],
        ),
        DirectoryReply::Registered
    ));
    for (name, generation, expires) in [("lab/second", None, false), ("lab/expired", Some(8), true)]
    {
        let peer = registry.owners[name];
        assert!(matches!(
            registry.request(
                peer,
                DirectoryRequest::Register {
                    name: name.into(),
                    addr: EndpointAddr::from_parts(
                        peer,
                        [
                            ip("10.42.0.3:7000"),
                            ip("10.43.0.3:7000"),
                            TransportAddr::Relay(relay_url()),
                        ],
                    ),
                    generation,
                },
            ),
            DirectoryReply::Registered
        ));
        if expires {
            registry.leases.get_mut(name).unwrap().1 = Instant::now();
        }
    }
    let reply = registry.request(endpoint_id(9), DirectoryRequest::List);
    let wire = serde_json::to_value(&reply).unwrap();
    assert_eq!(wire["status"], "list");
    let DirectoryReply::List { entries } = reply else {
        panic!("authorized directory list");
    };
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "lab/daemon");
    assert_eq!(entries[0].endpoint_id, owner);
    assert_eq!(entries[0].relay, relay_url());
    assert_eq!(
        entries[0].candidates,
        ["10.42.0.2:7000".parse::<SocketAddr>().unwrap()]
    );
    assert_eq!(entries[0].generation, Some(7));
    assert_eq!(entries[1].name, "lab/second");
    assert_eq!(entries[1].endpoint_id, endpoint_id(3));
    assert_eq!(entries[1].candidates.len(), 2);
    assert!(wire["entries"][1]["generation"].is_null());
    assert!(entries
        .iter()
        .all(|entry| (1..=LEASE.as_millis() as u64).contains(&entry.lease_remaining_ms)));
}

#[test]
fn directory_list_requires_lookup_permission_even_for_a_registration_owner() {
    let owner = endpoint_id(2);
    let mut registry = registry(owner);
    let wire = serde_json::json!({"op": "list"});
    let request = serde_json::from_value(wire).unwrap();
    assert!(matches!(
        registry.request(owner, request),
        DirectoryReply::Rejected { reason } if reason == "iroh_lookup_denied"
    ));
}

#[test]
fn directory_list_returns_an_empty_array_without_live_registrations() {
    let reply = registry(endpoint_id(2)).request(endpoint_id(9), DirectoryRequest::List);
    assert_eq!(
        serde_json::to_value(reply).unwrap(),
        serde_json::json!({"status": "list", "entries": []})
    );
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

#[test]
fn a_slow_old_write_cannot_bring_a_withdrawn_candidate_back() {
    // The mapped candidate is published, then withdrawn. The publish was slow
    // on the wire and lands at the directory only after the withdrawal did.
    let owner = endpoint_id(2);
    let mut directory = registry(owner);
    let mapped = ip("198.51.100.1:64001");
    let published = register_at(
        &mut directory,
        owner,
        7,
        vec![
            ip("10.42.0.2:7000"),
            mapped.clone(),
            TransportAddr::Relay(relay_url()),
        ],
    );
    assert!(matches!(published, DirectoryReply::Registered));
    assert!(lookup(&mut directory)
        .ip_addrs()
        .any(|a| TransportAddr::Ip(*a) == mapped));

    let withdrawn = register_at(
        &mut directory,
        owner,
        8,
        vec![ip("10.42.0.2:7000"), TransportAddr::Relay(relay_url())],
    );
    assert!(matches!(withdrawn, DirectoryReply::Registered));
    let after = lookup(&mut directory);
    assert!(!after.ip_addrs().any(|a| TransportAddr::Ip(*a) == mapped));

    // The slow write from before the withdrawal arrives now.
    let late = register_at(
        &mut directory,
        owner,
        6,
        vec![
            ip("10.42.0.2:7000"),
            mapped.clone(),
            TransportAddr::Relay(relay_url()),
        ],
    );
    let DirectoryReply::Rejected { reason } = late else {
        panic!("a write older than what the directory holds must be refused");
    };
    assert_eq!(reason, "iroh_registration_stale");
    let current = lookup(&mut directory);
    assert!(
        !current.ip_addrs().any(|a| TransportAddr::Ip(*a) == mapped),
        "the withdrawn candidate stays withdrawn"
    );
    assert_eq!(
        current.ip_addrs().count(),
        1,
        "the interface candidate is untouched"
    );
    assert_eq!(current.relay_urls().count(), 1);

    // The same generation re-sent (a retry that was not stale) is still accepted.
    let retry = register_at(
        &mut directory,
        owner,
        8,
        vec![ip("10.42.0.2:7000"), TransportAddr::Relay(relay_url())],
    );
    assert!(matches!(retry, DirectoryReply::Registered));
    let newer = register_at(
        &mut directory,
        owner,
        9,
        vec![
            ip("10.42.0.2:7000"),
            ip("198.51.100.1:64002"),
            TransportAddr::Relay(relay_url()),
        ],
    );
    assert!(matches!(newer, DirectoryReply::Registered));
    assert!(lookup(&mut directory)
        .ip_addrs()
        .any(|a| *a == "198.51.100.1:64002".parse().unwrap()));
}

#[test]
fn a_peer_without_a_generation_keeps_registering_as_before() {
    // A daemon built before the field existed sends none. The directory treats
    // it as the current generation rather than refusing it.
    let owner = endpoint_id(2);
    let mut directory = registry(owner);
    let mapped = ip("198.51.100.1:64001");
    let stale = register_at(
        &mut directory,
        owner,
        3,
        vec![
            ip("10.42.0.2:7000"),
            mapped.clone(),
            TransportAddr::Relay(relay_url()),
        ],
    );
    assert!(matches!(stale, DirectoryReply::Registered));
    let legacy = register(
        &mut directory,
        owner,
        vec![ip("10.42.0.2:7000"), TransportAddr::Relay(relay_url())],
    );
    assert!(matches!(legacy, DirectoryReply::Registered));
    let after = lookup(&mut directory);
    assert!(!after.ip_addrs().any(|a| TransportAddr::Ip(*a) == mapped));
    assert_eq!(after.ip_addrs().count(), 1);
}

#[test]
fn a_generation_rides_the_wire_without_changing_the_old_shape() {
    let legacy = serde_json::to_value(DirectoryRequest::Register {
        name: "lab/daemon".into(),
        addr: EndpointAddr::from_parts(endpoint_id(2), [ip("10.42.0.2:7000")]),
        generation: None,
    })
    .unwrap();
    assert!(legacy.get("generation").is_none(), "{legacy}");
    let parsed: DirectoryRequest = serde_json::from_value(serde_json::json!({
        "op": "register",
        "name": "lab/daemon",
        "addr": EndpointAddr::from_parts(endpoint_id(2), [ip("10.42.0.2:7000")]),
    }))
    .unwrap();
    let DirectoryRequest::Register { generation, .. } = parsed else {
        panic!("register");
    };
    assert_eq!(generation, None);
}

/// The registration frame exactly as a directory built before this lane parses
/// it: `deny_unknown_fields`, and no `generation` on either request.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, tag = "op", rename_all = "snake_case")]
#[allow(dead_code)]
enum PreMappingDirectory {
    Register { name: String, addr: EndpointAddr },
    Lookup { name: String },
}

#[test]
fn a_daemon_with_the_switch_off_writes_the_frame_an_old_directory_accepts() {
    // The promise is "with the switch off, nothing about the protocol changes",
    // and an older directory rejects any frame carrying a field it does not know.
    // So the daemon must not put `generation` on the wire unless it is holding a
    // lease -- this fixture is that old schema, not a guess about it.
    let silent = DirectoryRequest::Register {
        name: "lab/daemon".into(),
        addr: EndpointAddr::from_parts(endpoint_id(2), vec![ip("10.42.0.2:7000")]),
        generation: None,
    };
    let frame = serde_json::to_value(&silent).expect("frame serializes");
    assert!(
        frame.get("generation").is_none(),
        "a daemon that never asks for a mapping writes no new field: {frame}"
    );
    let parsed: PreMappingDirectory =
        serde_json::from_value(frame).expect("an older directory accepts the frame unchanged");
    let PreMappingDirectory::Register { name, .. } = parsed else {
        panic!("it is still a registration");
    };
    assert_eq!(name, "lab/daemon");

    // And the same frame from a daemon holding a lease does carry the field, so
    // the refusal path has something to compare -- an older directory is then
    // expected to reject it, which is why only the leased daemon sends it.
    let leased = DirectoryRequest::Register {
        name: "lab/daemon".into(),
        addr: EndpointAddr::from_parts(endpoint_id(2), vec![ip("10.42.0.2:7000")]),
        generation: Some(7),
    };
    let frame = serde_json::to_value(&leased).expect("frame serializes");
    assert_eq!(frame.get("generation").and_then(|v| v.as_u64()), Some(7));
    assert!(
        serde_json::from_value::<PreMappingDirectory>(frame).is_err(),
        "this is exactly the frame an older directory refuses"
    );
}
