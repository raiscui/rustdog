use super::*;

#[test]
fn invalid_auth_dictionary_should_fail_before_router_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("users");
    for bytes in [
        b"".as_slice(),
        b" \t\n  \n",
        b"malformed",
        b"user:\n",
        b"user: \t\n",
        b"user:partial",
        b"user:pass\nextra",
    ] {
        std::fs::write(&path, bytes).unwrap();
        let started = Instant::now();
        let err = open_router_session_tls(&["tcp/127.0.0.1:0".into()], Some(&path), None, None)
            .expect_err("invalid dictionary must prevent router startup");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(err.to_string().contains("Zenoh 认证字典"), "{err}");
        assert!(!err.to_string().contains("user:partial"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[test]
fn router_should_authenticate_after_its_dictionary_is_removed() {
    use crate::auth_credentials::AuthCredentials;
    let credentials = AuthCredentials {
        user: "fixture-user".into(),
        password: "synthetic:fixture".into(),
    };
    assert_authentication_after_dictionary_cleanup(&credentials, &credentials);
}

#[test]
fn router_should_authenticate_with_legacy_outer_whitespace() {
    use crate::auth_credentials::AuthCredentials;
    let daemon_credentials = AuthCredentials {
        user: " fixture-user  ".into(),
        password: " synthetic:fixture \r\n ".into(),
    };
    let client_credentials = AuthCredentials {
        user: "fixture-user".into(),
        password: "synthetic:fixture".into(),
    };
    assert_authentication_after_dictionary_cleanup(&daemon_credentials, &client_credentials);
}

fn assert_authentication_after_dictionary_cleanup(
    daemon_credentials: &crate::auth_credentials::AuthCredentials,
    client_credentials: &crate::auth_credentials::AuthCredentials,
) {
    let dir = tempfile::tempdir().unwrap();
    let dictionary = daemon_credentials
        .create_zenoh_dictionary(dir.path())
        .unwrap();
    let port = crate::test_support::test_ports::allocate_tcp_port();
    let endpoints = [format!("tcp/127.0.0.1:{port}")];
    let router = open_router_session_tls(&endpoints, Some(&dictionary), None, Some("127.0.0.1"))
        .expect("router should accept the complete startup dictionary");
    dictionary.close().unwrap();
    let config = session_config(
        "client",
        &endpoints,
        &[],
        Some(client_credentials),
        None,
        None,
        None,
    )
    .expect("client config should accept explicit credentials");
    let client = zenoh::open(config)
        .wait()
        .map_err(client_open_error)
        .expect("client should authenticate after the startup dictionary is removed");
    assert!(client
        .info()
        .routers_zid()
        .wait()
        .any(|zid| zid == router.zid()));
}

#[test]
fn scout_interfaces_should_leave_auto_when_no_candidates_exist() {
    assert_eq!(select_scout_interfaces(None, Vec::new), None);
    let mut config = Config::default();
    let key = "scouting/multicast/interface";
    let original = config.get_json(key).ok();
    insert_scout_interfaces(&mut config, Some("  "), Vec::new).unwrap();
    assert_eq!(config.get_json(key).ok(), original);
}

#[test]
fn scout_interfaces_should_sort_and_deduplicate_non_loopback_unicast_ipv4() {
    let candidates = [
        "192.168.1.10",
        "127.0.0.1",
        "224.0.0.224",
        "10.0.0.2",
        "0.0.0.0",
        "255.255.255.255",
        "::1",
        "192.168.1.10",
    ]
    .map(|ip| ip.parse().unwrap());
    let expected = Some("10.0.0.2,192.168.1.10".to_owned());
    assert_eq!(
        select_scout_interfaces(None, || candidates.to_vec()),
        expected
    );
    assert_eq!(
        select_scout_interfaces(None, || candidates.into_iter().rev().collect()),
        expected
    );
}

#[test]
fn scout_interfaces_should_use_explicit_override_without_enumerating() {
    for configured in ["Ethernet 2,192.168.1.10", "auto"] {
        assert_eq!(
            select_scout_interfaces(Some(configured), || panic!("must not enumerate")),
            Some(configured.to_owned())
        );
    }
}

#[test]
fn open_session_error_should_upgrade_windows_listen_access_denied() {
    let err = to_open_session_error(
        "拒绝访问。 (os error 5)",
        &[String::from("tcp/0.0.0.0:7447")],
    );

    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert!(err.to_string().contains("192.168.50.57:17447"));
    assert!(err.to_string().contains("0.0.0.0:7447"));
}

#[test]
fn locator_priority_should_prefer_preferred_tcp_over_link_local_and_serial() {
    let ordered = vec![
        "serial/COM3#baudrate=115200".to_string(),
        "tcp/169.254.105.229:7447".to_string(),
        "tcp/192.168.50.57:7447".to_string(),
        "tcp/127.0.0.1:7447".to_string(),
    ];

    let mut ordered = ordered;
    ordered.sort_by(|left, right| {
        locator_sort_key(left)
            .cmp(&locator_sort_key(right))
            .then_with(|| left.cmp(right))
    });

    assert_eq!(ordered[0], "tcp/127.0.0.1:7447");
    assert_eq!(ordered[1], "tcp/192.168.50.57:7447");
    assert_eq!(ordered[2], "tcp/169.254.105.229:7447");
    assert_eq!(ordered[3], "serial/COM3#baudrate=115200");
}

#[test]
fn parse_locator_socket_addr_should_ignore_metadata_suffix() {
    let addr = parse_locator_socket_addr("tcp/192.168.50.57:7447#so_sndbuf=65000").expect("addr");

    assert_eq!(addr, SocketAddr::from_str("192.168.50.57:7447").unwrap());
}
