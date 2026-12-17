//! 反向已认证直连为上传提供地址 (RAI-1205 / rustdog#225) 的同轮对照。
//!
//! 现场是三个真进程 (rendezvous + daemon + 客户端), 全部通过真实 CLI 入口
//! (`rdog control --transport iroh --put`) 驱动。用例只扮演"目录": 它给出哪一条直连候选,
//! 决定了这一轮"前向直连可不可得", 而反向那一半完全走生产代码。
//!
//! 拓扑 (同一台机器, 见各用例注释):
//!
//! - 客户端只绑 `127.0.0.1`, 接收端发布的是接口地址 —— 请求方发不出去的那条直连, 就是接收端
//!   在"前向"方向上够不到的那条; 接收端回拨到 `127.0.0.1` 却是一条真直连。
//! - 这不是家宽 NAT 的复现: 它证明的是**选路与回执**, 不是跨网打洞成功率。

#[path = "support/rdog_binary.rs"]
mod rdog_binary;

use rdog_binary::rdog_binary_path;
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

const TARGET: &str = "lab/rev";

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

/// 本机的一个非 loopback 地址: 整个夹具跑在它上面。
///
/// routable 模式的接收端不发布 loopback 候选, 而 iroh 的直连收敛也走 QAD 报出去的地址 ——
/// 中转和两端都放在这个地址上, "直连"才是 routable 模式承认的那种直连。
fn interface_ip() -> std::net::IpAddr {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").expect("probe socket");
    probe
        .connect("192.0.2.1:9")
        .expect("route probe (TEST-NET-1)");
    let ip = probe.local_addr().expect("local addr").ip();
    assert!(
        !ip.is_loopback() && !ip.is_unspecified(),
        "夹具需要一个非 loopback 地址, 这台机器只有 {ip}"
    );
    ip
}

fn write_config(dir: &Path, name: &str, value: &serde_json::Value) -> String {
    let path = dir.join(format!("{name}.json"));
    std::fs::write(&path, serde_json::to_vec(value).expect("config json")).expect("config file");
    path.display().to_string()
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).expect("config read")).expect("config json")
}

/// 等一行日志出现; 超时把日志尾部打出来 —— daemon 的拒绝原因都在那里。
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
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(25)..].join("\n");
    panic!("{marker} never appeared in {}:\n{tail}", log.display());
}

struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Harness {
    home: PathBuf,
    binary: PathBuf,
    client: String,
    daemon_id: iroh::EndpointId,
    client_id: iroh::EndpointId,
    remote: PathBuf,
    payload: Vec<u8>,
    _rendezvous: Owned,
    _daemon: Owned,
    daemon_log: PathBuf,
}

impl Harness {
    /// `probe_direct_via_relay` 是接收端接受探针的开关: 关掉它, 前向探针在握手就被拒
    /// (`error 120: peer doesn't support any known protocol`)。
    fn start(name: &str, size: usize, daemon_probe: bool) -> Self {
        let binary = rdog_binary_path();
        let home = std::env::temp_dir().join(format!("rdog-rev-{name}-{}", std::process::id()));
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

        let ip = interface_ip();
        let addr = |port: u16| format!("{ip}:{port}");
        let (directory, http, https, qad) = (
            free_udp_port(),
            free_tcp_port(),
            free_tcp_port(),
            free_udp_port(),
        );
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![ip.to_string()]).expect("relay cert");
        let cert_path = home.join("relay.pem");
        let key_path = home.join("relay-key.pem");
        std::fs::write(&cert_path, cert.pem()).expect("cert file");
        std::fs::write(&key_path, signing_key.serialize_pem()).expect("key file");

        let on_interface = |port: u16| SocketAddr::new(ip, port).to_string();
        let directory_config = serde_json::json!({
            "id": rendezvous_key.public(),
            "addr": addr(directory),
        });
        let relay = serde_json::json!({
            "url": format!("https://{}", addr(https)),
            "qad_port": qad,
            "root_cert": cert_path.display().to_string(),
        });
        let rendezvous = write_config(
            &home,
            "rendezvous",
            &serde_json::json!({
                "key_file": home.join("rendezvous.key").display().to_string(),
                "bind": on_interface(directory),
                "relay_http": on_interface(http),
                "relay_https": on_interface(https),
                "qad": on_interface(qad),
                "relay_cert": cert_path.display().to_string(),
                "relay_key": key_path.display().to_string(),
                "registrations": { TARGET: daemon_key.public() },
                "lookups": [client_key.public()],
                // 接收端发布的是接口地址 (loopback 在 routable 模式下不作为候选), 所以目录
                // 这一侧也必须是 routable, 否则登记会被判成"发布了不可拨的地址"。
                "routable": true,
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
                "routable": true,
                "probe_direct_via_relay": daemon_probe,
            }),
        );
        let client = write_config(
            &home,
            "client",
            &serde_json::json!({
                "key_file": home.join("client.key").display().to_string(),
                "directory": directory_config,
                "relay": relay,
                // 通配绑定: 请求方按接收端**发布出来的**地址拨直连 (这里是测试扮演的目录给的
                // 那个没人收包的地址)。绑定本身不制造"前向不可得", 那是目录那一半的事。
                "bind": "0.0.0.0:0",
                "routable": true,
                "direct_connect_timeout_ms": 1_000,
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
                // debug 是判别流程的一部分: 回拨、探针回执、每个 bulk 动词各一行。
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
            daemon_id: daemon_key.public(),
            client_id: client_key.public(),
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
            .env("RDOG_LOG_LEVEL", "info")
            .stdin(Stdio::null());
        command
    }

    fn source(&self) -> String {
        self.home.join("source.bin").display().to_string()
    }

    fn remote(&self) -> String {
        self.remote.display().to_string()
    }

    /// 一次真实 `--put --upload-json`; 返回 (输出, stderr 里的事件行)。
    fn put(&self, policy: Option<&str>) -> (Output, Vec<serde_json::Value>) {
        let mut command = self.control(vec![
            "--put",
            &self.source(),
            "--remote-path",
            &self.remote(),
            "--upload-json",
        ]);
        if let Some(policy) = policy {
            command.arg("--upload-policy").arg(policy);
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        run_capturing_events(command)
    }

    fn daemon_log(&self) -> String {
        std::fs::read_to_string(&self.daemon_log).unwrap_or_default()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if std::env::var_os("RDOG_KEEP_SCRATCH").is_none() {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }
}

fn run_capturing_events(mut command: Command) -> (Output, Vec<serde_json::Value>) {
    use std::io::{BufRead, BufReader};
    let mut child = command.spawn().expect("spawn rdog control");
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    let stderr = BufReader::new(child.stderr.take().expect("stderr"));
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        for line in stderr.lines() {
            let line = line.expect("stderr line");
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) {
                if event["schema"] == "rdog.iroh-upload-event.v1" {
                    sink.lock().unwrap().push(event);
                }
            }
            text.push_str(&line);
            text.push('\n');
        }
        text
    });
    let mut output = child.wait_with_output().expect("wait");
    output.stderr = reader.join().expect("stderr reader").into_bytes();
    let events = events.lock().unwrap().clone();
    (output, events)
}

/// 扮演目录: 客户端拿到什么直连候选, 由这里决定。
struct FakeDirectory {
    runtime: tokio::runtime::Runtime,
    endpoint: iroh::Endpoint,
}

impl FakeDirectory {
    fn install(harness: &Harness, direct: SocketAddr, relay_available: bool) -> Self {
        use iroh::{endpoint::presets, Endpoint, EndpointAddr, SecretKey, TransportAddr};

        let path = Path::new(&harness.client);
        let mut profile = read_json(path);
        let client_key: [u8; 32] = std::fs::read(harness.home.join("client.key"))
            .expect("client key")
            .try_into()
            .expect("32 byte key");
        let daemon_key: [u8; 32] = std::fs::read(harness.home.join("daemon.key"))
            .expect("daemon key")
            .try_into()
            .expect("32 byte key");
        let mut candidates = vec![TransportAddr::Ip(direct)];
        if relay_available {
            candidates.push(TransportAddr::Relay(
                profile["relay"]["url"]
                    .as_str()
                    .expect("relay url")
                    .parse()
                    .unwrap(),
            ));
        }
        let target =
            EndpointAddr::from_parts(SecretKey::from_bytes(&daemon_key).public(), candidates);
        let client = SecretKey::from_bytes(&client_key).public();
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let endpoint = runtime.block_on(async {
            Endpoint::builder(presets::Minimal)
                .secret_key(SecretKey::generate())
                .clear_ip_transports()
                .clear_address_lookup()
                .relay_mode(iroh::RelayMode::Disabled)
                .alpns(vec![b"rdog/iroh-directory/1".to_vec()])
                .bind_addr(SocketAddr::new(interface_ip(), 0))
                .expect("bind addr")
                .bind()
                .await
                .expect("bind")
        });
        let directory = endpoint.clone();
        runtime.spawn(async move {
            while let Some(incoming) = directory.accept().await {
                let conn = match incoming.await {
                    Ok(conn) => conn,
                    Err(_) => continue,
                };
                assert_eq!(conn.remote_id(), client);
                let Ok((mut send, mut read)) = conn.accept_bi().await else {
                    continue;
                };
                let lookup: serde_json::Value =
                    serde_json::from_slice(&read.read_to_end(2048).await.expect("lookup bytes"))
                        .expect("lookup json");
                assert_eq!(lookup, serde_json::json!({"op": "lookup", "name": TARGET}));
                send.write_all(
                    &serde_json::to_vec(&serde_json::json!({"status": "found", "addr": target}))
                        .expect("reply json"),
                )
                .await
                .expect("reply bytes");
                send.finish().expect("finish");
                let _ = send.stopped().await;
            }
        });
        profile["directory"] = serde_json::json!({
            "id": endpoint.id(),
            "addr": endpoint.addr().ip_addrs().next().expect("directory addr"),
        });
        std::fs::write(path, profile.to_string()).expect("client profile");
        Self { runtime, endpoint }
    }
}

impl Drop for FakeDirectory {
    fn drop(&mut self) {
        self.runtime.block_on(self.endpoint.close());
    }
}

/// 一个没人收包的 UDP 端口: 端口是"开"的, QUIC 握手永远等不到回应。
fn dead_direct_candidate() -> std::net::UdpSocket {
    std::net::UdpSocket::bind((interface_ip(), 0)).expect("dead candidate")
}

fn receipt_of(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout 不是一行回执: {}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// 校验落盘字节与 SHA-256 和原件一致, 并确认 daemon 只提交了一次。
fn assert_committed_once(harness: &Harness, receipt: &serde_json::Value) {
    use sha2::{Digest, Sha256};
    assert_eq!(receipt["state"], "committed", "{receipt}");
    assert_eq!(receipt["bytes"], harness.payload.len(), "{receipt}");
    assert_eq!(
        receipt["sha256"],
        format!("{:x}", Sha256::digest(&harness.payload)),
        "{receipt}"
    );
    assert_eq!(
        std::fs::read(&harness.remote).expect("landed file"),
        harness.payload
    );
    let transfer_id = receipt["transfer_id"].as_str().expect("transfer id");
    let log = harness.daemon_log();
    assert_eq!(
        log.matches(&format!(
            "iroh bulk ack verb=@file-end transfer_id={transfer_id} failed=false"
        ))
        .count(),
        1,
        "daemon 侧 @file-end 回执不是恰好一次"
    );
}

/// 前向直连不可得 (目录给的候选没人收包), 接收端回拨到请求方的连接是直连 ——
/// 文件走反向给出来的那个地址, 回执必须写得出来。
#[test]
fn reverse_probe_supplies_the_upload_address_when_forward_direct_is_absent() {
    let harness = Harness::start("reverse", 96 * 1024, true);
    let dead = dead_direct_candidate();
    let _directory = FakeDirectory::install(&harness, dead.local_addr().unwrap(), true);

    let (output, events) = harness.put(None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt = receipt_of(&output);
    eprintln!("receipt={receipt}");
    eprintln!("events={events:?}");
    assert_committed_once(&harness, &receipt);
    // 换到反向的证据: 路径是直连, 但地址不是前向给的。
    assert_eq!(receipt["initial_path"], "direct", "{receipt}");
    assert_eq!(receipt["final_path"], "direct", "{receipt}");
    assert_eq!(receipt["address_source"], "reverse", "{receipt}");
    assert_eq!(receipt["relay_used"], false, "{receipt}");

    let route = events
        .iter()
        .find(|event| event["event"] == "route")
        .unwrap_or_else(|| panic!("没有 route 事件: {events:?}"));
    assert_eq!(route["transfer_id"], receipt["transfer_id"]);
    assert_eq!(route["path"], "direct", "{route}");
    assert_eq!(route["address_source"], "reverse", "{route}");

    let log = harness.daemon_log();
    // 谁发起谁接受: 请求方发起前向探针, 接收端回拨并接受"回答一行"的那条连接。
    assert!(
        log.contains(&format!(
            "iroh direct probe reverse connected peer={}",
            harness.client_id
        )),
        "接收端回拨的对象不是这轮登记的请求方身份"
    );
    assert!(
        log.contains(&format!(
            "iroh connection accepted peer={}",
            harness.client_id
        )),
        "承载文件的数据连接不是同一个已登记身份"
    );
    // 探针只承载那一行 ping: 回拨连接上没有任何 bulk 动词。
    assert_eq!(
        log.matches("iroh ping dispatch path=direct-reverse")
            .count(),
        1,
        "回拨连接上的 @ping 不是恰好一次"
    );
}

/// 前向真的可用时保持旧路径: 不探针、不改变回执里的来源。
#[test]
fn forward_direct_keeps_the_legacy_path_and_never_probes() {
    let harness = Harness::start("forward", 64 * 1024, true);
    let (output, _) = harness.put(None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt = receipt_of(&output);
    assert_committed_once(&harness, &receipt);
    assert_eq!(receipt["initial_path"], "direct", "{receipt}");
    assert_eq!(receipt["final_path"], "direct", "{receipt}");
    assert_eq!(receipt["address_source"], "forward", "{receipt}");
    assert_eq!(receipt["relay_used"], false, "{receipt}");
    assert!(
        !harness.daemon_log().contains("iroh direct probe reverse"),
        "前向可用时不该回拨"
    );
}

/// 两边都不通: 如实报失败码, `address_source` 是 null 而不是 0 —— 并且目标文件不存在。
#[test]
fn both_directions_unavailable_reports_the_failure_code() {
    // 接收端没有开探针 (`error 120: peer doesn't support any known protocol`), 目录给的直连
    // 候选也没人收包: 前向与反向都不通。
    let harness = Harness::start("blocked", 32 * 1024, false);
    let dead = dead_direct_candidate();
    let _directory = FakeDirectory::install(&harness, dead.local_addr().unwrap(), true);

    let (output, _) = harness.put(Some("direct_only"));
    assert!(!output.status.success(), "strict 模式不该成功");
    let receipt = receipt_of(&output);
    assert_eq!(receipt["state"], "failed", "{receipt}");
    assert_eq!(receipt["address_source"], serde_json::Value::Null);
    assert_eq!(receipt["relay_used"], serde_json::Value::Null);
    let error = receipt["error"].as_str().expect("error text");
    assert!(
        error.contains("iroh_direct_path_unavailable"),
        "失败码缺失: {error}"
    );
    assert!(
        error.contains("reverse") || error.contains("probe"),
        "失败文案没有交代探针那一半: {error}"
    );
    assert!(!harness.remote.exists(), "失败留下了目标文件");
}
