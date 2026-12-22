//! RAI-591 的三条行为门: 中止之后能续上, 而且**不打断活着的 lane**。
//!
//! 现场是三个真进程 (rendezvous + daemon + 客户端), 不是替身: 中止的形状是"客户端进程消失,
//! daemon 那边还挂着它那条已准入的 lane"。
//!
//! - 修复 RAI-591 之前: 中止之后的每一次重跑都是 `iroh_path_unknown`, 只能等传输层自己超时
//!   (实测约 40 s) 或重启 daemon。
//! - 顶替规则写宽的代价 (本文件里两条并发的门盯着): 无条件关掉旧连接会把**正在搬的上传**打断,
//!   同一身份的并发传输也一并废掉 —— 这两格修复前是成立的, 不许退。

#[path = "support/rdog_binary.rs"]
mod rdog_binary;

use rdog_binary::rdog_binary_path;
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const TARGET: &str = "lab/bulk";

fn free_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("free port")
        .local_addr()
        .expect("bound addr")
        .port()
}

fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .expect("free udp port")
        .local_addr()
        .expect("bound udp addr")
        .port()
}

fn write_config(dir: &Path, name: &str, value: &serde_json::Value) -> String {
    let path = dir.join(format!("{name}.json"));
    std::fs::write(&path, serde_json::to_vec(value).expect("config json")).expect("config file");
    path.display().to_string()
}

fn wait_for(log: &Path, marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < deadline {
        if std::fs::read_to_string(log)
            .unwrap_or_default()
            .contains(marker)
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "{marker} never appeared in {}: {}",
        log.display(),
        std::fs::read_to_string(log).unwrap_or_default()
    );
}

struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn staged_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir.join(".rdog-partial"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok()?.metadata().ok().map(|meta| meta.len()))
                .sum()
        })
        .unwrap_or(0)
}

/// 一套跑起来的 rendezvous + daemon + 客户端 profile。
struct Harness {
    home: PathBuf,
    binary: PathBuf,
    client: String,
    remote: PathBuf,
    payload: Vec<u8>,
    _rendezvous: Owned,
    _daemon: Owned,
    daemon_log: PathBuf,
}

impl Harness {
    fn start(name: &str, size: usize) -> Self {
        let binary = rdog_binary_path();
        let home = std::env::temp_dir().join(format!("rdog-rai591-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("scratch home");

        let rendezvous_key = iroh::SecretKey::generate();
        let daemon_key = iroh::SecretKey::generate();
        let client_key = iroh::SecretKey::generate();
        for (label, key) in [
            ("rendezvous", &rendezvous_key),
            ("daemon", &daemon_key),
            ("client", &client_key),
        ] {
            std::fs::write(home.join(format!("{label}.key")), key.to_bytes()).expect("identity");
        }

        let addr = |port: u16| format!("127.0.0.1:{port}");
        let (directory, http, https, qad) = (
            free_udp_port(),
            free_tcp_port(),
            free_tcp_port(),
            free_udp_port(),
        );
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).expect("relay cert");
        let cert_path = home.join("relay.pem");
        let key_path = home.join("relay-key.pem");
        std::fs::write(&cert_path, cert.pem()).expect("cert file");
        std::fs::write(&key_path, signing_key.serialize_pem()).expect("key file");

        let directory_config = serde_json::json!({
            "id": rendezvous_key.public(),
            "addr": addr(directory),
        });
        let relay = serde_json::json!({
            "url": format!("https://{}", addr(https)),
            "qad_port": qad,
            "root_cert": cert_path.display().to_string(),
        });
        let loopback = |port: u16| SocketAddr::from(([127, 0, 0, 1], port)).to_string();

        let rendezvous = write_config(
            &home,
            "rendezvous",
            &serde_json::json!({
                "key_file": home.join("rendezvous.key").display().to_string(),
                "bind": loopback(directory),
                "relay_http": loopback(http),
                "relay_https": loopback(https),
                "qad": loopback(qad),
                "relay_cert": cert_path.display().to_string(),
                "relay_key": key_path.display().to_string(),
                "registrations": { TARGET: daemon_key.public() },
                "lookups": [client_key.public()],
            }),
        );
        let policy = home.join("policy.json");
        std::fs::write(
            &policy,
            serde_json::to_vec(&serde_json::json!({
                "allow": [client_key.public()],
                "revoked": [],
                "terminate": [],
                "parties": [],
            }))
            .expect("policy json"),
        )
        .expect("policy file");
        let daemon = write_config(
            &home,
            "daemon",
            &serde_json::json!({
                "key_file": home.join("daemon.key").display().to_string(),
                "directory": directory_config,
                "relay": relay,
                "name": TARGET,
                "allow": [client_key.public()],
                "policy_file": policy.display().to_string(),
            }),
        );
        let client = write_config(
            &home,
            "client",
            &serde_json::json!({
                "key_file": home.join("client.key").display().to_string(),
                "directory": directory_config,
                "relay": relay,
                "path": "direct",
            }),
        );

        let source = home.join("source.bin");
        let payload: Vec<u8> = (0..size as u32).map(|byte| (byte % 251) as u8).collect();
        std::fs::write(&source, &payload).expect("source bytes");

        let spawn = |name: &str, args: &[&str]| -> (Owned, PathBuf) {
            let log = home.join(format!("{name}.log"));
            let merged = std::fs::File::create(&log).expect("log file");
            let child = Command::new(&binary)
                .args(args)
                .current_dir(&home)
                .env("HOME", &home)
                .env("USERPROFILE", &home)
                .env("TMPDIR", &home)
                // debug 是判别流程的一部分: daemon 的 `iroh lane line … verb=@file-chunk`
                // 与 `iroh bulk ack …` 两行只在 debug 级出现, 而"这块到底到没到 / 回执写没写"
                // 正是 RAI-705 唯一能分开 (A)(B) 的证据。
                .env("RDOG_LOG_LEVEL", "debug")
                .stdin(Stdio::null())
                .stdout(merged.try_clone().expect("log clone"))
                .stderr(merged)
                .spawn()
                .expect("spawn rdog");
            (Owned(child), log)
        };

        let (rendezvous_child, rendezvous_log) =
            spawn("rendezvous", &["rendezvous", "-c", &rendezvous]);
        wait_for(&rendezvous_log, "iroh rendezvous ready");
        let (daemon_child, daemon_log) =
            spawn("daemon", &["daemon", "--transport", "iroh", "-c", &daemon]);
        wait_for(&daemon_log, "iroh daemon registered");

        Self {
            remote: home.join("landed.bin"),
            home: home.clone(),
            binary,
            client,
            payload,
            _rendezvous: rendezvous_child,
            _daemon: daemon_child,
            daemon_log,
        }
    }

    fn control(&self, extra: Vec<&str>) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .arg("control")
            .arg("--transport")
            .arg("iroh")
            .arg("--iroh-config")
            .arg(&self.client)
            .arg(TARGET)
            .args(extra)
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("TMPDIR", &self.home)
            .stdin(Stdio::null());
        command
    }

    fn put(&self, source: &str) -> Command {
        let mut command = self.control(vec![
            "--put",
            source,
            "--remote-path",
            &self.remote.display().to_string(),
        ]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }

    fn source(&self) -> String {
        self.home.join("source.bin").display().to_string()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[test]
fn peers_all_groups_names_without_trusting_lan_claims() {
    let harness = Harness::start("peers-view", 0);
    let profile = read_json(Path::new(&harness.client));
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(12)))
        .unwrap();
    let port = socket.local_addr().unwrap().port().to_string();
    let untrusted = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let advertised = format!("tcp/{}", untrusted.local_addr().unwrap());
    let responder = std::thread::spawn(move || {
        let mut packet = [0; 1024];
        let magic = b"rdog-peers/1";
        for _ in 0..2 {
            let (_, source) = socket.recv_from(&mut packet).unwrap();
            assert!(packet.starts_with(magic));
            for namespace in ["lab", "other"] {
                let mut reply = packet[..magic.len() + 16].to_vec();
                serde_json::to_writer(
                    &mut reply,
                    &serde_json::json!({
                        "name": "bulk", "namespace": namespace, "build": "local-claim",
                        "zenoh_listen": [advertised], "relay": "untrusted"
                    }),
                )
                .unwrap();
                socket.send_to(&reply, source).unwrap();
            }
        }
        socket
    });
    let peers = |extra: &[&str]| {
        Command::new(&harness.binary)
            .args(["peers", "--all", "--iroh-config", &harness.client, "--json"])
            .args(["--subnet", "127.0.0.1/32", "--port", &port])
            .args(extra)
            .current_dir(&harness.home)
            .env("HOME", &harness.home)
            .env("USERPROFILE", &harness.home)
            .env_remove("RDOG_AUTH_USER")
            .env_remove("RDOG_AUTH_PASSWORD")
            .output()
            .unwrap()
    };
    let now_ms = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let started = now_ms();
    let result = peers(&["--probe"]);
    assert!(result.status.success(), "{result:?}");
    let view: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(view["errors"], serde_json::json!({}));
    let sampled = view["directory_list_received_at_unix_ms"].as_u64().unwrap();
    assert!((started..=now_ms()).contains(&sampled), "{view}");
    let rows = view["peers"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{view}");
    assert_eq!(rows[0]["name"], TARGET);
    assert_eq!(
        rows[0]["sources"],
        serde_json::json!(["subnet", "directory"])
    );
    assert_eq!(rows[0]["lan"]["build"], "local-claim");
    assert!(rows[0]["lan"].get("rtt_ms").is_none());
    assert_eq!(rows[0]["directory"]["probe"]["path"], "direct");
    assert_eq!(
        rows[0]["directory"]["relay"]
            .as_str()
            .unwrap()
            .trim_end_matches('/'),
        profile["relay"]["url"].as_str().unwrap()
    );
    assert_eq!(rows[1]["name"], "other/bulk");
    assert_eq!(rows[1]["sources"], serde_json::json!(["subnet"]));
    assert!(rows[1].get("directory").is_none());
    let cached = Command::new(&harness.binary)
        .args([
            "peers",
            "--iroh-config",
            &harness.client,
            "--cached",
            "--json",
        ])
        .current_dir(&harness.home)
        .env("HOME", &harness.home)
        .env("USERPROFILE", &harness.home)
        .output()
        .unwrap();
    assert!(cached.status.success(), "{cached:?}");
    let cached: serde_json::Value = serde_json::from_slice(&cached.stdout).unwrap();
    assert_eq!(cached["source"], "directory_cached");
    let snapshot = cached["peers"].as_array().unwrap();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0]["name"], TARGET);
    assert!(snapshot[0].get("probe").is_none());
    let mut denied = profile;
    let denied_key = harness.home.join("denied.key");
    std::fs::write(&denied_key, iroh::SecretKey::generate().to_bytes()).unwrap();
    denied["key_file"] = serde_json::json!(denied_key);
    std::fs::write(&harness.client, denied.to_string()).unwrap();
    let partial = peers(&[]);
    let _held = responder.join().unwrap();
    assert!(!partial.status.success(), "{partial:?}");
    let partial: serde_json::Value = serde_json::from_slice(&partial.stdout).unwrap();
    assert_eq!(
        partial.get("directory_list_received_at_unix_ms"),
        Some(&serde_json::Value::Null)
    );
    assert!(
        partial["errors"]["directory"]
            .as_str()
            .unwrap()
            .contains("iroh_lookup_denied"),
        "{partial}"
    );
    assert_eq!(partial["peers"].as_array().unwrap().len(), 2);
    assert!(partial["peers"][0].get("directory").is_none());
    untrusted.set_nonblocking(true).unwrap();
    assert_eq!(
        untrusted.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let mismatch = peers(&["--directory", "iroh://127.0.0.1:0"]);
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("does not match"));
}

fn allow_auto_upload(harness: &Harness) {
    let policy_path = harness.home.join("policy.json");
    let mut policy = read_json(&policy_path);
    policy["bulk_relay"] = policy["allow"].clone();
    std::fs::write(&policy_path, policy.to_string()).unwrap();

    let client_path = Path::new(&harness.client);
    let mut profile = read_json(client_path);
    profile.as_object_mut().unwrap().remove("path");
    std::fs::write(client_path, profile.to_string()).unwrap();
}

#[test]
fn negotiated_upload_prefers_direct() {
    use sha2::{Digest, Sha256};
    let harness = Harness::start("auto-direct", 65_536);
    allow_auto_upload(&harness);
    let output = harness
        .put(&harness.source())
        .arg("--upload-json")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["state"], "committed");
    assert_eq!(receipt["upload_policy"], "auto");
    assert_eq!(receipt["initial_path"], "direct");
    assert_eq!(receipt["final_path"], "direct");
    assert_eq!(receipt["relay_used"], false);
    assert_eq!(receipt["route_events"], serde_json::json!([]));
    assert_eq!(receipt["bytes"], harness.payload.len());
    assert_eq!(
        receipt["sha256"],
        format!("{:x}", Sha256::digest(&harness.payload))
    );
    assert_eq!(std::fs::read(&harness.remote).unwrap(), harness.payload);
}

struct LookupFixture {
    runtime: tokio::runtime::Runtime,
    endpoint: iroh::Endpoint,
}

impl LookupFixture {
    fn install(harness: &Harness, direct: SocketAddr, relay_available: bool) -> Self {
        use iroh::{endpoint::presets, Endpoint, EndpointAddr, SecretKey, TransportAddr};

        let path = Path::new(&harness.client);
        let mut profile = read_json(path);
        let client_key: [u8; 32] = std::fs::read(harness.home.join("client.key"))
            .unwrap()
            .try_into()
            .unwrap();
        let daemon_key: [u8; 32] = std::fs::read(harness.home.join("daemon.key"))
            .unwrap()
            .try_into()
            .unwrap();
        let mut candidates = vec![TransportAddr::Ip(direct)];
        if relay_available {
            candidates.push(TransportAddr::Relay(
                profile["relay"]["url"].as_str().unwrap().parse().unwrap(),
            ));
        }
        let target =
            EndpointAddr::from_parts(SecretKey::from_bytes(&daemon_key).public(), candidates);
        let client = SecretKey::from_bytes(&client_key).public();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let bind = SocketAddr::new(direct.ip(), 0);
        if direct.is_ipv6() {
            profile["routable"] = true.into();
            profile["bind"] = bind.to_string().into();
        }
        let endpoint = runtime.block_on(async {
            Endpoint::builder(presets::Minimal)
                .secret_key(SecretKey::generate())
                .clear_ip_transports()
                .clear_address_lookup()
                .relay_mode(iroh::RelayMode::Disabled)
                .alpns(vec![b"rdog/iroh-directory/1".to_vec()])
                .bind_addr(bind)
                .unwrap()
                .bind()
                .await
                .unwrap()
        });
        let directory = endpoint.clone();
        runtime.spawn(async move {
            while let Some(incoming) = directory.accept().await {
                let conn = incoming.await.unwrap();
                let (mut send, mut read) = conn.accept_bi().await.unwrap();
                let lookup: serde_json::Value =
                    serde_json::from_slice(&read.read_to_end(2048).await.unwrap()).unwrap();
                assert_eq!(conn.remote_id(), client);
                assert_eq!(lookup, serde_json::json!({"op": "lookup", "name": TARGET}));
                send.write_all(
                    &serde_json::to_vec(&serde_json::json!({"status": "found", "addr": target}))
                        .unwrap(),
                )
                .await
                .unwrap();
                send.finish().unwrap();
                let _ = send.stopped().await;
            }
        });
        profile["directory"] = serde_json::json!({
            "id": endpoint.id(),
            "addr": endpoint.addr().ip_addrs().next().unwrap(),
        });
        profile["direct_connect_timeout_ms"] = 1_000.into();
        std::fs::write(path, profile.to_string()).unwrap();
        Self { runtime, endpoint }
    }
}

impl Drop for LookupFixture {
    fn drop(&mut self) {
        self.runtime.block_on(self.endpoint.close());
    }
}

struct DirectProxy {
    addr: SocketAddr,
    forward: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DirectProxy {
    fn new(receiver: SocketAddr) -> Self {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let upstream = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let downstream = std::net::UdpSocket::bind(("::1", 0)).unwrap();
        upstream.set_nonblocking(true).unwrap();
        downstream.set_nonblocking(true).unwrap();
        let addr = downstream.local_addr().unwrap();
        let forward = Arc::new(AtomicBool::new(true));
        let active = forward.clone();
        let thread = std::thread::spawn(move || {
            let mut packet = vec![0; 65_536];
            let mut client = None;
            while active.load(Ordering::Relaxed) {
                let mut busy = false;
                if let Ok((size, from)) = downstream.recv_from(&mut packet) {
                    client = Some(from);
                    upstream.send_to(&packet[..size], receiver).unwrap();
                    busy = true;
                }
                if let Ok((size, from)) = upstream.recv_from(&mut packet) {
                    if let Some(to) = client.filter(|_| from == receiver) {
                        downstream.send_to(&packet[..size], to).unwrap();
                    }
                    busy = true;
                }
                if !busy {
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
        });
        Self {
            addr,
            forward,
            thread: Some(thread),
        }
    }

    fn cut(&mut self) {
        self.forward
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

impl Drop for DirectProxy {
    fn drop(&mut self) {
        self.cut();
    }
}

fn changed_policy(harness: &Harness, change: impl FnOnce(&mut serde_json::Value)) {
    let path = harness.home.join("policy.json");
    let mut policy = read_json(&path);
    change(&mut policy);
    let staged = path.with_extension("new");
    std::fs::write(&staged, policy.to_string()).unwrap();
    std::fs::rename(staged, path).unwrap();
}

fn observe_put(
    mut command: Command,
    mut on_event: impl FnMut(serde_json::Value),
) -> (std::process::Output, Duration) {
    use std::io::{BufRead, BufReader};
    let started = Instant::now();
    let mut child = command.spawn().unwrap();
    let stderr = BufReader::new(child.stderr.take().unwrap());
    let mut messages = String::new();
    for line in stderr.lines() {
        let line = line.unwrap();
        messages.push_str(&line);
        messages.push('\n');
        if let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) {
            if event["schema"] == "rdog.iroh-upload-event.v1" {
                on_event(event);
            }
        }
    }
    let mut output = child.wait_with_output().unwrap();
    output.stderr = messages.into_bytes();
    let duration = started.elapsed();
    eprintln!("upload total {} ms", duration.as_millis());
    (output, duration)
}

fn assert_upload_receipt(harness: &Harness, output: &std::process::Output) -> serde_json::Value {
    use sha2::{Digest, Sha256};
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["state"], "committed");
    assert_eq!(receipt["upload_policy"], "auto");
    assert_eq!(receipt["confirmed_offset"], harness.payload.len());
    assert_eq!(receipt["bytes"], harness.payload.len());
    assert_eq!(
        receipt["sha256"],
        format!("{:x}", Sha256::digest(&harness.payload))
    );
    assert_eq!(std::fs::read(&harness.remote).unwrap(), harness.payload);
    let transfer_id = receipt["transfer_id"].as_str().unwrap();
    let log = std::fs::read_to_string(&harness.daemon_log).unwrap();
    assert_eq!(
        log.matches(&format!(
            "iroh bulk ack verb=@file-end transfer_id={transfer_id} failed=false"
        ))
        .count(),
        1
    );
    receipt
}

#[test]
fn negotiated_upload_uses_relay_after_one_direct_budget() {
    let harness = Harness::start("auto-relay", 65_536);
    allow_auto_upload(&harness);
    let unreachable = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let _directory = LookupFixture::install(&harness, unreachable.local_addr().unwrap(), true);
    let mut command = harness.put(&harness.source());
    command.arg("--upload-json").env("RDOG_LOG_LEVEL", "info");
    let (output, _) = observe_put(command, |_| {});
    let receipt = assert_upload_receipt(&harness, &output);
    assert_eq!(receipt["initial_path"], "relay");
    assert_eq!(receipt["final_path"], "relay");
    assert_eq!(receipt["relay_used"], true);
    assert_eq!(receipt["route_events"], serde_json::json!([]));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("iroh_path=direct unavailable").count(),
        1,
        "{stderr}"
    );
}

#[test]
fn negotiated_upload_switches_after_confirmed_bytes_and_rechecks_revocation() {
    for mode in ["auto-switch", "auto-revoked", "direct-only-cut"] {
        let revoke = mode == "auto-revoked";
        let strict = mode == "direct-only-cut";
        let harness = Harness::start(mode, 4 * 1024 * 1024);
        allow_auto_upload(&harness);
        std::fs::write(
            harness.home.join("rdog.toml"),
            "[file_transfer]\nchunk_ack_timeout_ms = 1500\n",
        )
        .unwrap();
        let log = std::fs::read_to_string(harness.home.join("rendezvous.log")).unwrap();
        let receiver = log
            .lines()
            .find_map(|line| {
                line.split_once("candidates=")?
                    .1
                    .split(',')
                    .next()?
                    .trim()
                    .parse::<SocketAddr>()
                    .ok()
            })
            .unwrap();
        let mut direct = DirectProxy::new(receiver);
        let _directory = LookupFixture::install(&harness, direct.addr, true);
        let mut command = harness.put(&harness.source());
        command.arg("--upload-json").env("RDOG_LOG_LEVEL", "info");
        if strict {
            command.args(["--upload-policy", "direct_only"]);
        }
        let mut events = Vec::new();
        let split = harness.payload.len() / 2;
        let write_tail = |bytes: &[u8]| {
            use std::io::{Seek, SeekFrom, Write};
            let mut source = std::fs::OpenOptions::new()
                .write(true)
                .open(harness.source())
                .unwrap();
            source.seek(SeekFrom::Start(split as u64)).unwrap();
            source.write_all(bytes).unwrap();
        };
        let (output, _) = observe_put(command, |event| {
            match event["event"].as_str().unwrap() {
                "route" => {
                    assert_eq!(event["path"], "direct");
                    assert!(
                        (1..split as u64).contains(&event["confirmed_offset"].as_u64().unwrap())
                    );
                    if revoke {
                        changed_policy(&harness, |policy| {
                            policy["revoked"] = policy["allow"].clone();
                            policy["terminate"] = policy["allow"].clone();
                        });
                    } else if !strict {
                        write_tail(&vec![0; harness.payload.len() - split]);
                    }
                    direct.cut();
                }
                "route_change" => {
                    assert!(!revoke && !strict);
                    assert_eq!(event["path"], "relay");
                    assert!(event["confirmed_offset"].as_u64().unwrap() < split as u64);
                    write_tail(&harness.payload[split..]);
                }
                "fallback_attempt" => assert_eq!(event["path"], "relay"),
                other => panic!("unexpected event {other}"),
            }
            events.push(event);
        });
        let confirmed = events[0]["confirmed_offset"].as_u64().unwrap();
        if revoke || strict {
            assert!(!output.status.success());
            let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(receipt["state"], "failed");
            assert_eq!(receipt["relay_used"], false);
            assert_eq!(receipt["final_path"], "direct");
            if revoke {
                assert!(
                    receipt["error"]
                        .as_str()
                        .unwrap()
                        .contains("iroh_target_denied"),
                    "{receipt}"
                );
            } else {
                assert_eq!(receipt["upload_policy"], "direct_only");
                assert!(!String::from_utf8_lossy(&output.stderr).contains("iroh_path=relay"));
            }
            assert!(!harness.remote.exists());
            assert!(staged_bytes(&harness.home) >= confirmed);
        } else {
            let receipt = assert_upload_receipt(&harness, &output);
            assert_eq!(receipt["initial_path"], "direct");
            assert_eq!(receipt["final_path"], "relay");
            assert_eq!(receipt["relay_used"], true);
            assert_eq!(receipt["resume_honored"], true);
            let kinds: Vec<_> = events
                .iter()
                .map(|e| e["event"].as_str().unwrap())
                .collect();
            assert_eq!(kinds, ["route", "fallback_attempt", "route_change"]);
            assert!(events
                .iter()
                .all(|e| e["transfer_id"] == receipt["transfer_id"]));
            assert!(
                events[2]["confirmed_offset"].as_u64() > events[1]["confirmed_offset"].as_u64()
            );
            let [event] = receipt["route_events"].as_array().unwrap().as_slice() else {
                panic!("{receipt}")
            };
            assert_eq!(event["transfer_id"], receipt["transfer_id"]);
            assert_eq!(event["from"], "direct");
            assert_eq!(event["to"], "relay");
            assert!(event["offset"].as_u64().unwrap() >= confirmed);
        }
    }
}

#[test]
fn strict_uploads_never_send_a_chunk_over_relay() {
    for constraint in ["request", "legacy_profile", "receiver"] {
        let harness = Harness::start(constraint, 65_536);
        allow_auto_upload(&harness);
        if constraint == "receiver" {
            changed_policy(&harness, |policy| {
                policy["bulk_relay"] = serde_json::json!([])
            });
        }
        let unreachable = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let _directory = LookupFixture::install(&harness, unreachable.local_addr().unwrap(), true);
        if constraint == "legacy_profile" {
            let path = Path::new(&harness.client);
            let mut profile = read_json(path);
            profile["path"] = "direct".into();
            std::fs::write(path, profile.to_string()).unwrap();
        }
        let mut command = harness.put(&harness.source());
        command.arg("--upload-json");
        if constraint != "receiver" {
            command.args([
                "--upload-policy",
                if constraint == "request" {
                    "direct_only"
                } else {
                    "auto"
                },
            ]);
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["state"], "failed");
        assert_eq!(receipt["relay_used"], serde_json::Value::Null);
        assert_eq!(receipt["initial_path"], "unknown");
        assert!(
            receipt["error"]
                .as_str()
                .unwrap()
                .contains("iroh_direct_path_unavailable"),
            "{receipt}"
        );
        assert_no_output_files(&harness);
        let log = std::fs::read_to_string(&harness.daemon_log).unwrap();
        assert!(
            wire_verbs(&log).iter().all(|verb| !verb.starts_with('@')),
            "{log}"
        );
    }
}

#[test]
fn auto_reports_when_neither_route_is_available() {
    let harness = Harness::start("auto-unavailable", 65_536);
    allow_auto_upload(&harness);
    let unreachable = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let _directory = LookupFixture::install(&harness, unreachable.local_addr().unwrap(), false);
    let output = harness
        .put(&harness.source())
        .arg("--upload-json")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["state"], "failed");
    assert_eq!(receipt["relay_used"], serde_json::Value::Null);
    assert!(
        receipt["error"]
            .as_str()
            .unwrap()
            .contains("iroh_upload_route_unavailable"),
        "{receipt}"
    );
    assert_no_output_files(&harness);
}

fn force_client_relay(harness: &Harness) {
    let mut profile = read_json(Path::new(&harness.client));
    profile["path"] = serde_json::json!("relay");
    std::fs::write(&harness.client, profile.to_string()).expect("relay client profile");
}

#[test]
fn only_put_uses_prewarm_and_a_probe_failure_releases_the_port_without_open() {
    let harness = Harness::start("prewarm-put-only", 17);
    let bind = free_udp_port();
    let mut profile = read_json(Path::new(&harness.client));
    profile["routable"] = serde_json::json!(true);
    profile["bulk_prewarm"] = serde_json::json!(true);
    profile["bind"] = serde_json::json!(format!("127.0.0.1:{bind}"));
    std::fs::write(&harness.client, profile.to_string()).unwrap();
    let source = harness.source();
    let put = harness.put(&source).output().unwrap();
    let error = String::from_utf8_lossy(&put.stderr);
    assert_eq!(put.status.code(), Some(1), "{error}");
    assert!(error.contains("iroh direct probe forward dial"), "{error}");
    assert!(
        error.contains("iroh direct probe endpoint closed"),
        "{error}"
    );
    assert!(
        error.contains("iroh_bulk_prewarm_tuple_unavailable"),
        "{error}"
    );
    let log = std::fs::read_to_string(&harness.daemon_log).unwrap();
    assert!(wire_verbs(&log).is_empty(), "{log}");
    assert_no_output_files(&harness);
    drop(std::net::UdpSocket::bind(("127.0.0.1", bind)).unwrap());

    let get = harness
        .control(vec![
            "--get",
            &source,
            "--local-path",
            harness.remote.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&get.stderr);
    assert!(get.status.success(), "{error}");
    assert!(!error.contains("iroh direct probe forward dial"), "{error}");
    assert_eq!(std::fs::read(&harness.remote).unwrap(), harness.payload);
}

#[test]
fn prewarm_relay_lock_rejects_same_identity_on_other_ports_including_directory_lookup() {
    use sha2::{Digest, Sha256};
    let harness = Harness::start("prewarm-relay-lock", 17);
    let mut profile = read_json(Path::new(&harness.client));
    let key = std::fs::read(profile["key_file"].as_str().unwrap()).unwrap();
    let peer = iroh::SecretKey::from_bytes(&key.try_into().unwrap()).public();
    let relay: iroh::RelayUrl = profile["relay"]["url"].as_str().unwrap().parse().unwrap();
    let dir = harness.home.join(".rdog/iroh-relay-locks");
    std::fs::create_dir_all(&dir).unwrap();
    let hash = Sha256::digest(relay.as_str().as_bytes());
    let lock = std::fs::File::create(dir.join(format!("{peer}-{hash:x}.lock"))).unwrap();
    lock.try_lock().unwrap();
    let source = harness.source();
    let independent = harness.home.join("independent.bin");
    let direct = harness
        .control(vec![
            "--get",
            &source,
            "--local-path",
            independent.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        direct.status.success(),
        "{}",
        String::from_utf8_lossy(&direct.stderr)
    );
    assert_eq!(std::fs::read(independent).unwrap(), harness.payload);
    let before = std::fs::read_to_string(&harness.daemon_log).unwrap().len();
    profile["routable"] = serde_json::json!(true);
    profile["bulk_prewarm"] = serde_json::json!(true);
    let directory_id = profile["directory"]["id"].clone();
    profile["directory"] = serde_json::json!({
        "id": directory_id, "via_relay": true, "relay": {
            "url": profile["relay"]["url"], "root_cert": profile["relay"]["root_cert"],
        },
    });
    for args in [
        vec![
            "--put",
            &source,
            "--remote-path",
            harness.remote.to_str().unwrap(),
        ],
        vec!["--get", &source, "--local-path", source.as_str()],
    ] {
        profile["bind"] = serde_json::json!(format!("127.0.0.1:{}", free_udp_port()));
        std::fs::write(&harness.client, profile.to_string()).unwrap();
        let result = harness.control(args).output().unwrap();
        let error = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{error}");
        assert!(error.contains("iroh_relay_identity_busy"), "{error}");
        assert!(!error.contains("iroh direct probe forward dial"), "{error}");
    }
    let log = std::fs::read_to_string(&harness.daemon_log).unwrap();
    assert!(wire_verbs(&log[before..]).is_empty());
    assert_no_output_files(&harness);
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap_or_else(|err| panic!("{path:?}: {err}")))
        .expect("JSON")
}

fn wire_verbs(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains("iroh lane line bytes="))
        .filter_map(|line| line.split_once(" verb=").map(|(_, verb)| verb))
        .collect()
}

fn assert_no_output_files(harness: &Harness) {
    assert!(!harness.remote.exists());
    assert!(!harness.home.join(".rdog-partial").exists());
    assert!(!harness
        .home
        .join("landed.bin.rdog-partial-download")
        .exists());
}

fn join_bulk_halves(harness: &Harness, client: &Path, daemon: &Path) -> std::process::Output {
    Command::new(&harness.binary)
        .args(["bulk-path", "join"])
        .args([client, daemon])
        .current_dir(&harness.home)
        .env("HOME", &harness.home)
        .env("USERPROFILE", &harness.home)
        .output()
        .expect("join")
}

#[test]
fn bulk_zero_load_opt_in_joins_aborted_halves_without_files_or_chunks() {
    let harness = Harness::start("zero-opt-in", 17);
    force_client_relay(&harness);
    let source = harness.source();
    let landed = harness.remote.to_str().unwrap();
    let client_path = harness.home.join("bulk-path.client.json");
    let daemon_path = harness.home.join("bulk-path.daemon.json");

    for (direction, mut command) in [
        ("put", harness.put(&source)),
        (
            "get",
            harness.control(vec!["--get", &source, "--local-path", landed]),
        ),
    ] {
        let before = std::fs::read_to_string(&harness.daemon_log).unwrap().len();
        let output = command
            .args(["--bulk-zero-load-evidence", "--bulk-path-json"])
            .arg(&client_path)
            .output()
            .expect("bulk command");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("iroh_direct_path_unavailable"), "{stderr}");
        assert_no_output_files(&harness);
        assert_eq!(std::fs::read(&source).unwrap(), harness.payload);

        let client = read_json(&client_path);
        let daemon = read_json(&daemon_path);
        assert_eq!(client["direction"], direction);
        assert_eq!(daemon["direction"], "put");
        for field in ["build", "attempt_id", "transfer_id"] {
            assert!(client[field]
                .as_str()
                .is_some_and(|value| !value.is_empty()));
            assert_eq!(client[field], daemon[field], "{field}");
        }
        for (endpoint, half) in [("client", &client), ("daemon", &daemon)] {
            assert_eq!(half["endpoint"], endpoint);
            assert_eq!(half["path_class"], "relay");
            assert_eq!(half["aborted"], true);
            assert_eq!(half["bulk_bytes"], 0);
            assert_eq!(half["wire_bytes"], 0);
            assert_eq!(half["chunks"], 0);
        }
        let id = daemon["transfer_id"].as_str().unwrap();
        let ack = format!("iroh bulk ack verb=@file-cancel transfer_id={id} failed=false");
        let deadline = Instant::now() + Duration::from_secs(2);
        let log = loop {
            let current = std::fs::read_to_string(&harness.daemon_log).unwrap();
            let tail = &current[before..];
            if tail
                .split_inclusive('\n')
                .any(|line| line.ends_with('\n') && line.contains(&ack))
            {
                break current;
            }
            assert!(
                Instant::now() < deadline,
                "{ack} missing\nclient: {stderr}\ndaemon: {tail}"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        let log = &log[before..];
        assert_eq!(wire_verbs(log), ["@put-file", "@file-cancel"]);
        assert!(log.contains("iroh bulk refused code=iroh_direct_path_unavailable"));

        let joined = join_bulk_halves(&harness, &client_path, &daemon_path);
        assert_eq!(joined.status.code(), Some(1));
        let joined: serde_json::Value = serde_json::from_slice(&joined.stdout).unwrap();
        let report = &joined["reports"][0];
        assert_eq!(report["status"], "joined");
        assert_eq!(report["reason"], "bulk_path_inconclusive_aborted");
        assert_eq!(report["relay_bytes_zero"], serde_json::Value::Null);
    }
}

#[test]
fn bulk_zero_load_default_keeps_wire_silent_on_initial_refusal() {
    let harness = Harness::start("zero-default", 17);
    force_client_relay(&harness);
    let source = harness.source();
    let landed = harness.remote.to_str().unwrap();
    let evidence = harness.home.join("bulk-path.client.json");
    for mut command in [
        harness.put(&source),
        harness.control(vec!["--get", &source, "--local-path", landed]),
    ] {
        let output = command
            .arg("--bulk-path-json")
            .arg(&evidence)
            .output()
            .expect("bulk command");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("iroh_direct_path_unavailable"), "{stderr}");
        assert_eq!(read_json(&evidence)["bulk_bytes"], 0);
        assert!(!harness.home.join("bulk-path.daemon.json").exists());
        assert_no_output_files(&harness);
    }
    let log = std::fs::read_to_string(&harness.daemon_log).unwrap();
    assert!(!log.contains("iroh lane line bytes="), "{log}");
}

#[test]
fn bulk_zero_load_opt_in_keeps_direct_payload_evidence() {
    let harness = Harness::start("zero-direct", 17);
    let client_path = harness.home.join("bulk-path.client.json");
    let output = harness
        .put(&harness.source())
        .args(["--bulk-zero-load-evidence", "--bulk-path-json"])
        .arg(&client_path)
        .output()
        .expect("direct put");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(&harness.remote).unwrap(), harness.payload);
    let client = read_json(&client_path);
    let daemon_path = harness.home.join("bulk-path.daemon.json");
    let daemon = read_json(&daemon_path);
    for field in ["build", "attempt_id", "transfer_id"] {
        assert!(client[field]
            .as_str()
            .is_some_and(|value| !value.is_empty()));
        assert_eq!(client[field], daemon[field], "{field}");
    }
    for (endpoint, half) in [("client", client), ("daemon", daemon)] {
        assert_eq!(half["endpoint"], endpoint);
        assert_eq!(half["path_class"], "direct");
        assert_eq!(half["aborted"], false);
        assert_eq!(half["bulk_bytes"], harness.payload.len());
        assert!(half["wire_bytes"].as_u64().is_some_and(|bytes| bytes > 0));
        assert!(half["chunks"].as_u64().is_some_and(|chunks| chunks > 0));
    }
    let log = std::fs::read_to_string(&harness.daemon_log).unwrap();
    assert_eq!(wire_verbs(&log), ["@put-file", "@file-chunk", "@file-end"]);
    let joined = join_bulk_halves(&harness, &client_path, &daemon_path);
    assert!(
        joined.status.success(),
        "{}",
        String::from_utf8_lossy(&joined.stderr)
    );
    let joined: serde_json::Value = serde_json::from_slice(&joined.stdout).unwrap();
    assert_eq!(joined["reports"][0]["status"], "joined");
    assert_eq!(joined["reports"][0]["relay_bytes_zero"], true);
}

#[test]
fn bulk_zero_load_invalid_put_and_get_inputs_send_no_bulk_requests() {
    let harness = Harness::start("zero-invalid", 17);
    force_client_relay(&harness);
    let source = harness.source();
    let landed = harness.remote.to_str().unwrap();
    let evidence = harness.home.join("bulk-path.client.json");
    for (args, message) in [
        (
            vec!["--put", &source, "--remote-path", " \t "],
            "@put-file 路径为空",
        ),
        (
            vec!["--get", " \t ", "--local-path", landed],
            "@get-file 路径为空",
        ),
        (
            vec!["--put", &source, "--remote-path", "a/../b"],
            "@put-file 路径拒绝",
        ),
        (
            vec!["--get", "a/.rdog-partial/x", "--local-path", landed],
            "file_transfer_staging_path_reserved",
        ),
        (
            vec![
                "--get",
                &source,
                "--local-path",
                "missing-parent/landed.bin",
            ],
            "--local-path 需要现有目录",
        ),
    ] {
        let output = harness
            .control(args)
            .args(["--bulk-zero-load-evidence", "--bulk-path-json"])
            .arg(&evidence)
            .output()
            .expect("invalid transfer");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(message), "{stderr}");
        assert!(!stderr.contains("iroh_path="), "{stderr}");
        assert!(!evidence.exists());
        assert!(!harness.home.join("bulk-path.daemon.json").exists());
    }
    let log = std::fs::read_to_string(&harness.daemon_log).unwrap();
    assert!(wire_verbs(&log).is_empty(), "{log}");
    assert_no_output_files(&harness);
}

#[test]
fn bulk_zero_load_rejects_a_conflicting_daemon_evidence_output_before_dial() {
    let harness = Harness::start("zero-conflicting-output", 17);
    force_client_relay(&harness);
    let mut names = vec!["bulk-path.daemon.json", "BULK-PATH.DAEMON.JSON"];
    if cfg!(windows) {
        names.extend(["bulk-path.daemon.json. ", "bulk-path.daemon.json:stream"]);
    }
    for name in names {
        let output = harness
            .put(&harness.source())
            .args(["--bulk-zero-load-evidence", "--bulk-path-json", name])
            .output()
            .expect("conflicting output");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains("--bulk-path-json 需要独立的普通文件"),
            "{stderr}"
        );
        assert!(!stderr.contains("iroh_path="), "{stderr}");
    }
    let log = std::fs::read_to_string(&harness.daemon_log).unwrap();
    assert!(wire_verbs(&log).is_empty(), "{log}");
    assert_no_output_files(&harness);
}

/// 跑到"字节已经在过线、但还没提交"那一刻再杀: 用 daemon 侧的暂存文件判, 比抢进度行稳。
fn kill_mid_upload(harness: &Harness, mut child: Child) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut staged = 0;
    while Instant::now() < deadline {
        staged = staged_bytes(&harness.home);
        if staged > 0 && staged < harness.payload.len() as u64 {
            break;
        }
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let _ = child.kill();
    let _ = child.wait();
    staged
}

#[test]
fn a_put_killed_mid_upload_resumes_on_the_first_retry() {
    let harness = Harness::start("abort", 64 * 1024 * 1024);
    let staged = kill_mid_upload(
        &harness,
        harness.put(&harness.source()).spawn().expect("first put"),
    );
    assert!(
        staged > 0 && staged < harness.payload.len() as u64,
        "第一次必须真的传到一半再被打断 (暂存 {staged} / {} 字节)",
        harness.payload.len()
    );
    assert!(
        !harness.remote.exists(),
        "提交前被打断就不该有落盘的目标文件"
    );

    // **一条命令**: 中止之后的第一次重跑就要能续上 (内部按可重试码重拨, 不重启 daemon)。
    let retry = harness.put(&harness.source()).output().expect("retry put");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&retry.stdout),
        String::from_utf8_lossy(&retry.stderr)
    );
    let daemon_tail = std::fs::read_to_string(&harness.daemon_log).unwrap_or_default();
    assert!(
        retry.status.success(),
        "中止之后的第一次重跑必须续上 (exit={:?}); 输出:\n{combined}\ndaemon:\n{daemon_tail}",
        retry.status.code()
    );
    assert!(
        combined.contains("resume=honored"),
        "必须真的续上而不是从头来:\n{combined}"
    );
    assert_eq!(
        std::fs::read(&harness.remote).expect("landed file"),
        harness.payload
    );
}

#[test]
fn the_daemon_logs_both_halves_of_the_ack_discriminant() {
    // RAI-705 的判别流程完全靠 daemon 这两行: 客户端只看得见"回执没到", 分不出 daemon 没写、
    // 写了没回、还是首块根本没到达。它们只在 debug 级出现, 所以这里同时钉住"debug 起得来"与
    // "两行确实打出来" —— 否则现场只能靠猜。
    let harness = Harness::start("acklog", 320 * 1024);
    let put = harness.put(&harness.source()).output().expect("put");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&put.stdout),
        String::from_utf8_lossy(&put.stderr)
    );
    assert!(put.status.success(), "单文件上传必须成功:\n{combined}");
    assert_eq!(
        std::fs::read(&harness.remote).expect("landed file"),
        harness.payload
    );

    let log = std::fs::read_to_string(&harness.daemon_log).unwrap_or_default();
    assert!(
        log.contains("verb=@file-chunk"),
        "daemon 必须记录收到的块 (判据的第一半):\n{log}"
    );
    let acks = log.matches("iroh bulk ack verb=@file-chunk").count();
    assert!(
        acks >= 2,
        "320 KiB = 2 块, 每块都要有一条回执已写出的记录 (判据的第二半), 实际 {acks}:\n{log}"
    );
}

#[test]
fn a_ping_during_an_upload_does_not_break_it() {
    let harness = Harness::start("ping", 128 * 1024 * 1024);
    let upload = harness.put(&harness.source()).spawn().expect("upload");

    let deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < deadline && staged_bytes(&harness.home) == 0 {
        std::thread::sleep(Duration::from_millis(2));
    }
    // 同一条身份的第二条连接: 只读 ping。它自己可能拿不到路 (修复前就是这样), 但它
    // **不许**把正在搬的那条 lane 顶掉。
    let ping = harness.control(vec!["@ping#7"]).output().expect("ping");
    let ping_text = format!(
        "{}{}",
        String::from_utf8_lossy(&ping.stdout),
        String::from_utf8_lossy(&ping.stderr)
    );

    assert!(
        ping.status.success(),
        "只读 ping 自己必须成立 (exit={:?}); 输出:\n{ping_text}",
        ping.status.code()
    );

    let upload = upload.wait_with_output().expect("upload result");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&upload.stdout),
        String::from_utf8_lossy(&upload.stderr)
    );
    let daemon_tail = std::fs::read_to_string(&harness.daemon_log).unwrap_or_default();
    assert!(
        upload.status.success(),
        "传输中打一条只读 ping 不许打断上传 (upload exit={:?}, ping exit={:?});\nupload:\n{combined}\nping:\n{ping_text}\ndaemon:\n{daemon_tail}",
        upload.status.code(),
        ping.status.code()
    );
    assert_eq!(
        std::fs::read(&harness.remote).expect("landed file"),
        harness.payload,
        "上传必须完整落盘 (ping: {} 字节输出, exit={:?})",
        ping_text.len(),
        ping.status.code()
    );
}

#[test]
fn two_uploads_from_one_identity_do_not_kill_each_other() {
    let harness = Harness::start("concurrent", 128 * 1024 * 1024);
    let second_source = harness.home.join("second.bin");
    std::fs::write(
        &second_source,
        &harness.payload[..harness.payload.len() / 2],
    )
    .expect("second");
    let second_remote = harness.home.join("second-landed.bin");

    let first = harness
        .put(&harness.source())
        .spawn()
        .expect("first upload");
    let deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < deadline && staged_bytes(&harness.home) == 0 {
        std::thread::sleep(Duration::from_millis(2));
    }
    let second = harness
        .control(vec![
            "--put",
            &second_source.display().to_string(),
            "--remote-path",
            &second_remote.display().to_string(),
        ])
        .output()
        .expect("second upload");

    let first = first.wait_with_output().expect("first result");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    let daemon_tail = std::fs::read_to_string(&harness.daemon_log).unwrap_or_default();
    assert!(
        first.status.success(),
        "先开始的那条上传不许被后来的连接打断 (exit={:?}, second exit={:?});\nfirst:\n{combined}\nsecond:\n{}{}\ndaemon:\n{daemon_tail}",
        first.status.code(),
        second.status.code(),
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        std::fs::read(&harness.remote).expect("landed file"),
        harness.payload,
        "先来的上传必须完整落盘"
    );
}
