//! `with_bulk_lane_at` 的执行模型回归测试 (真机 panic: "Cannot start a runtime from within a runtime")。
//!
//! 回环 TCP 替身 (`bulk_tests`) 照不到这一格: 它根本不经过 `IrohLineTransport`, 也就不会有
//! "同步接口背后 `handle.block_on`" 这件事。所以这里的替身是**真 quinn 流、真 loopback 端点对**,
//! 客户端走的正是产品那条路: `with_bulk_lane_at` → `runtime().block_on` → 握手 → body →
//! `IrohBulkLane::request` → `IrohLineTransport::write_message` → `handle.block_on`。
//!
//! 负对照: 把 `with_bulk_lane_at` 里的握手与 body 挪回 async 块 (即 panic 之前的形状), 这条用例
//! 会 panic 在 "Cannot start a runtime from within a runtime"。

use super::*;
use iroh::endpoint::Connection;
use std::io::Write as _;

// 必须与产品客户端连的 ALPN 一致: `with_bulk_lane_at` 用 `CONTROL_ALPN` 发起连接。
const TEST_ALPN: &[u8] = super::CONTROL_ALPN;

/// 一个够用的"准入 lane 对端": 读一行握手, 回 `admitted`, 之后每条 `@ping` 回一行 pong 的 `@response`。
async fn serve_admitted_fixture(conn: Connection) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let handshake = read_line(&mut recv).await?;
    assert!(handshake.contains("\"op\":\"admit\""), "{handshake}");
    send.write_all(b"{\"status\":\"admitted\"}\n").await?;
    loop {
        let Ok(line) = read_line(&mut recv).await else {
            break;
        };
        if line.starts_with("@ping") {
            send.write_all(b"@response {\"pong\":true}\n").await?;
        }
    }
    let _ = send.finish();
    Ok(())
}

/// 客户端的 256 KiB 块 → base64 之后约 341 KiB 一行。daemon 的读循环必须能收下并回一行。
async fn serve_echo_fixture(conn: Connection) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let handshake = read_line(&mut recv).await?;
    assert!(handshake.contains("\"op\":\"admit\""), "{handshake}");
    send.write_all(b"{\"status\":\"admitted\"}\n").await?;
    loop {
        let Ok(line) = read_line(&mut recv).await else {
            break;
        };
        if line.starts_with("@ping") {
            send.write_all(b"@response {\"pong\":true}\n").await?;
        } else {
            // 回一行带长度的回执: 只有整行都被 daemon 侧读进来才会到达这里。
            send.write_all(format!("@response {{\"len\":{}}}\n", line.len()).as_bytes())
                .await?;
        }
    }
    let _ = send.finish();
    Ok(())
}

async fn read_line(recv: &mut RecvStream) -> Result<String> {
    let mut buffer = Vec::new();
    loop {
        match recv.read_chunk(64 * 1024).await? {
            None => break,
            Some(bytes) => {
                buffer.extend_from_slice(&bytes);
                if buffer.contains(&b'\n') {
                    break;
                }
            }
        }
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == b'\n')
        .unwrap_or(buffer.len());
    Ok(String::from_utf8_lossy(&buffer[..end]).into_owned())
}

/// 读走握手与下一条请求、**永不回执**, 并让连接保持开着。
///
/// "回执没来"与"连接断了"在客户端是两条完全不同的结论 (前者是本端不知道对端做了什么), 而这两条
/// 只能靠"读超时那一刻连接还开着"分开。这个对端把前者造出来: 请求确实被读走了, 就是没有答案。
async fn serve_silent_fixture(conn: Connection) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let handshake = read_line(&mut recv).await?;
    assert!(handshake.contains("\"op\":\"admit\""), "{handshake}");
    send.write_all(b"{\"status\":\"admitted\"}\n").await?;
    let _ = read_line(&mut recv).await;
    // 保持连接直到对端自己关: 客户端读超时时 `close_reason()` 必须是 `None`。
    let _ = timeout(CONNECT, conn.closed()).await;
    Ok(())
}

/// 写一份 32 字节的 identity 文件与一个最小 `ClientConfig`: `path=direct`, 直连 loopback 端点,
/// 因此不需要 relay / 目录的任何证书。
fn client_config_for(key_file: &Path) -> ClientConfig {
    let mut file = File::create(key_file).expect("identity file");
    file.write_all(&[7u8; 32]).expect("identity bytes");
    ClientConfig {
        key_file: key_file.to_path_buf(),
        directory: Directory {
            id: SecretKey::generate().public(),
            addr: None,
            via_relay: false,
            relay: None,
        },
        relay: Relay {
            url: "https://relay.invalid:443".parse().expect("relay url"),
            qad_port: 1,
            root_cert: key_file.to_path_buf(),
        },
        path: Some(Route::Direct),
        probe_direct_via_relay: false,
        bulk_prewarm: false,
        direct_connect_timeout_ms: None,
        routable: false,
        bind: Some("127.0.0.1:0".parse().expect("bind")),
        lease_ttl_ms: None,
        frame_timeout_ms: None,
    }
}

#[test]
fn a_ping_over_the_real_line_transport_survives_the_single_runtime() {
    // 这条用例覆盖的正是真机上 panic 的那一格: 同步 `IrohBulkLane` 被一次 `runtime().block_on`
    // 包着, 而它每次读写都是 `handle.block_on`。修好之前, 握手那次写就会 panic。
    let dir = std::env::temp_dir().join(format!("rdog-lane-runtime-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let cfg = client_config_for(&dir.join("client.key"));

    let rt = runtime().expect("runtime");
    let server_key = SecretKey::generate();
    let (server, addr) = rt.block_on(async {
        let server = endpoint(
            server_key,
            Some("127.0.0.1:0".parse().unwrap()),
            TEST_ALPN,
            None,
        )
        .await
        .expect("fixture endpoint");
        let addr = server.addr();
        (server, addr)
    });
    let acceptor = {
        let server = server.clone();
        rt.spawn(async move {
            if let Ok(Some(incoming)) = timeout(CONNECT, server.accept()).await {
                if let Ok(conn) = incoming.await {
                    let _ = serve_admitted_fixture(conn).await;
                }
            }
        })
    };

    let reply = with_bulk_lane_at(cfg, addr, |lane| lane.request("@ping", CONNECT))
        .map_err(|err| err.to_string())
        .expect("the lane handshake and one request must run without nesting block_on")
        .expect("@ping must be answered");
    assert!(reply.contains("\"pong\":true"), "{reply}");

    rt.block_on(async {
        let _ = timeout(CONNECT, server.close()).await;
    });
    acceptor.abort();
    rt.shutdown_background();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bulk_sized_chunk_line_is_read_and_answered() {
    // 真机现场: 握手通过、`@put-file` 也回了, 但第一块 (256 KiB 载荷 → base64 后约 341 KiB 一行)
    // 等不到回执。这里用同尺寸的一行直接压同一条传输路径, 把"帧太大 / 行读取卡住"与"别的状态"
    // 分开。
    let dir = std::env::temp_dir().join(format!("rdog-lane-bigline-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let cfg = client_config_for(&dir.join("client.key"));

    let rt = runtime().expect("runtime");
    let server_key = SecretKey::generate();
    let (server, addr) = rt.block_on(async {
        let server = endpoint(
            server_key,
            Some("127.0.0.1:0".parse().unwrap()),
            TEST_ALPN,
            None,
        )
        .await
        .expect("fixture endpoint");
        let addr = server.addr();
        (server, addr)
    });
    let acceptor = {
        let server = server.clone();
        rt.spawn(async move {
            if let Ok(Some(incoming)) = timeout(CONNECT, server.accept()).await {
                if let Ok(conn) = incoming.await {
                    let _ = serve_echo_fixture(conn).await;
                }
            }
        })
    };

    let payload = "A".repeat(256 * 1024);
    let line = format!("@file-chunk:{{\"transfer_id\":\"t\",\"offset\":0,\"data\":\"{payload}\"}}");
    let expected = line.len();
    let reply = with_bulk_lane_at(cfg, addr, move |lane| lane.request(&line, CONNECT))
        .map_err(|err| err.to_string())
        .expect("the lane must hand a bulk-sized line through")
        .expect("a bulk-sized line must be answered");
    assert!(
        reply.contains(&format!("\"len\":{expected}")),
        "回执里的长度必须与整行一致: {reply}"
    );

    rt.block_on(async {
        let _ = timeout(CONNECT, server.close()).await;
    });
    acceptor.abort();
    rt.shutdown_background();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_read_timeout_on_a_live_connection_maps_to_the_ack_unanswered_code() {
    // RAI-705: "回执没来"与"连接断了"必须给出两个不同的结论 —— 前者是本端不知道对端做了什么
    // (chunk 可能已落盘, `@file-end` 甚至可能已提交), 后者才是"对端没了"。这条映射靠"超时那一
    // 刻连接还开着"成立, 所以对端读走请求、永不回执、连接保持打开: 结果与链路快慢无关。
    let dir = std::env::temp_dir().join(format!("rdog-lane-acktimeout-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let cfg = client_config_for(&dir.join("client.key"));

    let rt = runtime().expect("runtime");
    let server_key = SecretKey::generate();
    let (server, addr) = rt.block_on(async {
        let server = endpoint(
            server_key,
            Some("127.0.0.1:0".parse().unwrap()),
            TEST_ALPN,
            None,
        )
        .await
        .expect("fixture endpoint");
        let addr = server.addr();
        (server, addr)
    });
    let acceptor = {
        let server = server.clone();
        rt.spawn(async move {
            if let Ok(Some(incoming)) = timeout(CONNECT, server.accept()).await {
                if let Ok(conn) = incoming.await {
                    let _ = serve_silent_fixture(conn).await;
                }
            }
        })
    };

    let err = with_bulk_lane_at(cfg, addr, |lane| {
        lane.request(
            "@file-chunk:{\"transfer_id\":\"t\",\"offset\":0,\"data\":\"\"}",
            Duration::from_millis(300),
        )
    })
    .map_err(|err| err.to_string())
    .expect("the lane handshake must succeed")
    .expect_err("对端不回执, 这次请求必须超时");
    assert_eq!(
        err.kind,
        LaneFailure::AckUnansweredLive,
        "连接仍开着时必须是 Live, 决定端到端能不能重放的就是这一格: {err}"
    );
    assert!(err.message.contains(BULK_CHUNK_ACK_UNANSWERED), "{err}");
    assert!(
        err.message.contains("对端连接仍开着"),
        "连接没断时必须如实说, 否则会把人指向网络: {err}"
    );

    rt.block_on(async {
        let _ = timeout(CONNECT, server.close()).await;
    });
    acceptor.abort();
    rt.shutdown_background();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bulk_zero_load_ack_loss_keeps_one_deadline_and_only_received_evidence() {
    use crate::transfer_cli::{
        iroh_exchange, run_get, BulkPathRecorder, ExchangeError, LineExchange, Reply,
        ZERO_LOAD_EVIDENCE_BUDGET,
    };

    struct RefusedPath<P>(P);
    impl<P: LineExchange> LineExchange for RefusedPath<P> {
        fn request(&self, line: &str) -> std::result::Result<Reply, ExchangeError> {
            panic!("unexpected regular bulk request: {line}");
        }

        fn request_probe(
            &self,
            line: &str,
            deadline: Instant,
        ) -> std::result::Result<Reply, ExchangeError> {
            self.0.request_probe(line, deadline)
        }

        fn observe_path(&self) -> Option<PathObservation> {
            Some(PathObservation {
                class: PathClass::Relay,
                direct_addr: None,
                relay: None,
            })
        }
    }

    for open_acked in [false, true] {
        let dir =
            std::env::temp_dir().join(format!("rdog-lane-zero-load-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let cfg = client_config_for(&dir.join("client.key"));
        let rt = runtime().unwrap();
        let (server, addr) = rt.block_on(async {
            let server = endpoint(
                SecretKey::generate(),
                Some("127.0.0.1:0".parse().unwrap()),
                TEST_ALPN,
                None,
            )
            .await
            .unwrap();
            let addr = server.addr();
            (server, addr)
        });
        let acceptor = rt.spawn({
            let server = server.clone();
            async move {
                let conn = server.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                assert!(read_line(&mut recv)
                    .await
                    .unwrap()
                    .contains("\"op\":\"admit\""));
                send.write_all(b"{\"status\":\"admitted\"}\n")
                    .await
                    .unwrap();
                let open = read_line(&mut recv).await.unwrap();
                let open: serde_json::Value =
                    serde_json::from_str(open.strip_prefix("@put-file:").unwrap()).unwrap();
                let id = open["transfer_id"].as_str().unwrap();
                assert_eq!(
                    open,
                    serde_json::json!({
                        "transfer_id": id, "attempt_id": "lost-ack"
                    })
                );
                let mut evidence = None;
                if open_acked {
                    tokio::time::sleep(ZERO_LOAD_EVIDENCE_BUDGET / 2).await;
                    let reply = serde_json::json!({
                        "code": LANE_REFUSED_CODE,
                        "error": crate::bulk_path::IROH_DIRECT_PATH_UNAVAILABLE,
                        "evidence": {"transfer_id": id, "attempt_id": "lost-ack", "aborted": true,
                            "endpoint": "daemon", "bulk_bytes": 0}
                    });
                    send.write_all(format!("@response {reply}\n").as_bytes())
                        .await
                        .unwrap();
                    let cancel = read_line(&mut recv).await.unwrap();
                    assert_eq!(
                        cancel,
                        format!("@file-cancel:{}", serde_json::json!({"transfer_id": id}))
                    );
                    evidence = Some(reply["evidence"].to_string());
                } else {
                    let followup = timeout(CONNECT, read_line(&mut recv)).await.unwrap();
                    assert!(followup.map_or(true, |line| line.is_empty()));
                }
                let _ = timeout(CONNECT, conn.closed()).await;
                evidence
            }
        });

        let client_half = dir.join("bulk-path.client.json");
        let client_file = client_half.clone();
        let daemon_half = dir.join("bulk-path.daemon.json");
        let local = dir.join("landed.bin");
        let (err, started) = with_bulk_lane_at(cfg, addr, {
            let local = local.clone();
            move |lane| {
                let peer = RefusedPath(iroh_exchange(lane, 30_000));
                let mut recorder = BulkPathRecorder::new(
                    "lost-ack".to_string(),
                    PathCapability::PATH_AWARE_CHECKED_PER_CHUNK,
                    Some(client_half),
                );
                recorder.enable_zero_load_evidence(Duration::ZERO);
                let start = Instant::now();
                let err = run_get(&peer, &mut recorder, "source.bin", &local).unwrap_err();
                (err, start)
            }
        })
        .unwrap();
        assert!(
            err.contains(crate::bulk_path::IROH_DIRECT_PATH_UNAVAILABLE),
            "{err}"
        );
        let elapsed = started.elapsed();
        eprintln!("zero-load ACK loss: open_acked={open_acked}, elapsed={elapsed:?}");
        assert!(
            elapsed < ZERO_LOAD_EVIDENCE_BUDGET + Duration::from_millis(750),
            "open_acked={open_acked} elapsed={elapsed:?}"
        );
        assert!(!local.exists());
        assert!(!dir.join("landed.bin.rdog-partial-download").exists());
        let expected = rt.block_on(async { timeout(CONNECT, acceptor).await.unwrap().unwrap() });
        assert_eq!(std::fs::read_to_string(&daemon_half).ok(), expected);
        let client: serde_json::Value =
            serde_json::from_slice(&std::fs::read(client_file).unwrap()).unwrap();
        assert_eq!(client["aborted"], true);
        assert_eq!(client["bulk_bytes"], 0);
        rt.block_on(server.close());
        rt.shutdown_background();
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// 下载方向的真流回归: 客户端 `run_get` 跑在一条真 quinn 流上, 对端按 daemon 的形状回
/// `@get-file` / `@file-read` (末帧带 `evidence`)。
///
/// 真机 `--get` 出现过"握手成功但一块回执都没有、被外层 timeout 杀掉"的现场; 这条用例覆盖同一
/// 传输路径, 用来把"客户端读循环 / 帧尺寸"与"网络慢"分开。
#[test]
fn a_download_runs_over_the_real_line_transport() {
    use crate::transfer_cli::{iroh_exchange, run_get, BulkPathRecorder};
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use sha2::{Digest, Sha256};

    let dir = std::env::temp_dir().join(format!("rdog-lane-get-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let cfg = client_config_for(&dir.join("client.key"));

    let payload: Vec<u8> = (0..300_000u32).map(|byte| (byte % 251) as u8).collect();
    let sha = format!("{:x}", Sha256::digest(&payload));

    let rt = runtime().expect("runtime");
    let server_key = SecretKey::generate();
    let (server, addr) = rt.block_on(async {
        let server = endpoint(
            server_key,
            Some("127.0.0.1:0".parse().unwrap()),
            TEST_ALPN,
            None,
        )
        .await
        .expect("fixture endpoint");
        let addr = server.addr();
        (server, addr)
    });
    let served = payload.clone();
    let served_sha = sha.clone();
    let acceptor = {
        let server = server.clone();
        rt.spawn(async move {
            let Ok(Some(incoming)) = timeout(CONNECT, server.accept()).await else {
                return;
            };
            let Ok(conn) = incoming.await else { return };
            let Ok((mut send, mut recv)) = conn.accept_bi().await else {
                return;
            };
            let _ = read_line(&mut recv).await;
            let _ = send.write_all(b"{\"status\":\"admitted\"}\n").await;
            while let Ok(line) = read_line(&mut recv).await {
                let reply = if line.starts_with("@get-file") {
                    format!(
                        "@response {{\"kind\":\"file-transfer\",\"state\":\"reading\",\"size\":{},\"sha256\":\"{served_sha}\"}}\n",
                        served.len()
                    )
                } else if line.starts_with("@file-read") {
                    let request: serde_json::Value = serde_json::from_str(
                        line.split_once(':').map(|(_, payload)| payload).unwrap_or("{}"),
                    )
                    .unwrap_or_default();
                    let offset = request["offset"].as_u64().unwrap_or(0) as usize;
                    let length = request["length"].as_u64().unwrap_or(0) as usize;
                    let end = (offset + length).min(served.len());
                    let block = &served[offset.min(served.len())..end];
                    let eof = end >= served.len();
                    let evidence = if eof {
                        // 与 daemon 半快照同尺寸: 末帧因此最容易撞上响应行预算。
                        ", \"evidence\":{\"schema\":\"rdog.bulk-path.v1\",\"attempt_id\":\"a\",\"transfer_id\":\"t\",\"direction\":\"get\",\"path_aware\":true,\"bulk_path_pin\":false,\"bulk_path_checked_per_chunk\":true,\"path_class\":\"direct\",\"direct_addr\":null,\"bulk_bytes\":300000,\"wire_bytes\":400000,\"chunks\":9,\"concurrency_suspected\":null,\"endpoint\":\"daemon\",\"relay_tx_before\":null,\"relay_tx_after\":null,\"relay_rx_before\":null,\"relay_rx_after\":null,\"relay_sample_available\":false,\"aborted\":false,\"verdict\":\"relay_sample_unavailable\"}"
                    } else {
                        ""
                    };
                    let line = format!(
                        "@response {{\"kind\":\"file-transfer\",\"offset\":{offset},\"length\":{},\"data\":\"{}\",\"eof\":{eof}{evidence}}}",
                        block.len(),
                        BASE64.encode(block)
                    );
                    // daemon 的响应行有统一上限 (`crate::control_frames::CONTROL_RESPONSE_MAX_BYTES`), 超了会被包成
                    // `output_budget_exceeded` 或截断 —— 末帧还带着 `evidence`, 最容易撞上这条。
                    assert!(
                        line.len() < crate::control_frames::CONTROL_RESPONSE_MAX_BYTES,
                        "回执行 {} 字节, 撞上响应预算 {}",
                        line.len(),
                        crate::control_frames::CONTROL_RESPONSE_MAX_BYTES
                    );
                    format!("{line}\n")
                } else {
                    "@response {\"pong\":true}\n".to_string()
                };
                if send.write_all(reply.as_bytes()).await.is_err() {
                    break;
                }
                if line.starts_with("@file-read") && reply.contains("\"eof\":true") {
                    // 与 daemon 的收尾同形: 先把写半边 finish 掉, 再等对端关连接 —— 直接丢连接
                    // 会把末帧连同回执一起丢在地上 (客户端就报 connection lost)。
                    let _ = send.finish();
                    let _ = timeout(CONNECT, conn.closed()).await;
                    return;
                }
            }
        })
    };

    let target = dir.join("landed.bin");
    let target_for_lane = target.clone();
    let receipt = with_bulk_lane_at(cfg, addr, move |lane| {
        let exchange_peer = iroh_exchange(lane, 5_000);
        let mut recorder = BulkPathRecorder::new(
            "lane-get-test".to_string(),
            crate::bulk_path::PathCapability::PATH_AWARE_CHECKED_PER_CHUNK,
            target_for_lane.with_file_name("bulk-path.json").into(),
        );
        run_get(
            &exchange_peer,
            &mut recorder,
            "/remote/file.bin",
            &target_for_lane,
        )
    })
    .map_err(|err| err.to_string())
    .expect("the lane ran")
    .expect("the download must finish over the real transport");

    assert_eq!(receipt.bytes, payload.len() as u64);
    assert_eq!(std::fs::read(&target).expect("landed file"), payload);

    rt.block_on(async {
        let _ = timeout(CONNECT, server.close()).await;
    });
    acceptor.abort();
    rt.shutdown_background();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// RAI-591: lane 被中止之后的第二次尝试
// ---------------------------------------------------------------------------

/// 真 daemon 那一段: 真 `serve_admitted` → `serve_lane` → `serve_bulk_request` → 会话表,
/// 只把传输换成 loopback 的 quinn 流。客户端中途消失时留在它这里的会话就是真现场。
fn serve_real_daemon_lane(
    rt: &Runtime,
    server: &Endpoint,
    admission: Arc<Mutex<admission::Admission>>,
) -> tokio::task::JoinHandle<()> {
    let server = server.clone();
    rt.spawn(async move {
        let Ok(Some(incoming)) = timeout(CONNECT, server.accept()).await else {
            return;
        };
        let Ok(conn) = incoming.await else { return };
        let Ok((send, read)) = conn.accept_bi().await else {
            return;
        };
        let transport = ControlTransport::Iroh(IrohLineTransport::new(send, read, CONNECT));
        let probe = conn.clone();
        let peer = conn.remote_id();
        let ledger = RelayLedger::start(&conn);
        let _ = tokio::task::spawn_blocking(move || {
            let sampler = PathSampler::Lane {
                conn: &probe,
                routable: false,
                ledger: Some(&ledger),
            };
            let mut gate = BulkPathGate::new(ADMITTED_LANE_PATH_CAPABILITY);
            serve_admitted(
                transport, peer, "loopback", admission, &sampler, &mut gate, None,
            )
        })
        .await;
    })
}

/// 真准入状态: 策略文件里放行这条 loopback 客户端 (identity 固定成 `[7u8; 32]` 那份)。
fn loopback_admission(dir: &Path, target: EndpointId) -> Arc<Mutex<admission::Admission>> {
    let client = SecretKey::from_bytes(&[7u8; 32]).public();
    let policy = dir.join("policy.json");
    // 直接写策略 JSON: `save_policy` 的持久化会 fsync 父目录, Windows 上打开目录当文件会失败
    // (仓库里其它用它的 fixture 都按 linux 分流), 而这里要的只是"策略文件存在且能读"。
    let body = admission::Policy {
        allow: std::collections::BTreeSet::from([client]),
        ..admission::Policy::default()
    };
    std::fs::write(&policy, serde_json::to_vec(&body).expect("policy json")).expect("policy file");
    Arc::new(Mutex::new(admission::Admission::new(policy, target)))
}

#[test]
fn a_lane_aborted_mid_upload_still_resumes_on_the_next_attempt() {
    use crate::transfer_cli::{iroh_exchange, run_put, BulkPathRecorder, TransferIdStore};
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use sha2::{Digest, Sha256};

    let dir = std::env::temp_dir().join(format!("rdog-lane-abort-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let key_file = dir.join("client.key");
    let local = dir.join("source.bin");
    let remote = dir.join("landed.bin");
    let payload: Vec<u8> = (0..400_000u32).map(|byte| (byte % 251) as u8).collect();
    std::fs::write(&local, &payload).expect("source bytes");
    let sha = format!("{:x}", Sha256::digest(&payload));
    let transfer_id = "rai591-abort".to_string();

    let rt = runtime().expect("runtime");
    let server_key = SecretKey::generate();
    let (server, addr) = rt.block_on(async {
        let server = endpoint(
            server_key.clone(),
            Some("127.0.0.1:0".parse().unwrap()),
            TEST_ALPN,
            None,
        )
        .await
        .expect("fixture endpoint");
        let addr = server.addr();
        (server, addr)
    });
    let admission = loopback_admission(&dir, server_key.public());

    // 第一次尝试: open + 一块, 然后客户端直接消失 (没有 `@file-end`, 也没有 `@file-cancel`)。
    let first_serve = serve_real_daemon_lane(&rt, &server, Arc::clone(&admission));
    let first_chunk = &payload[..100_000];
    let open = serde_json::json!({
        "transfer_id": transfer_id,
        "attempt_id": "attempt-1",
        "path": remote.display().to_string(),
        "size": payload.len(),
        "sha256": sha,
        "resume": false,
    });
    let first = with_bulk_lane_at(client_config_for(&key_file), addr.clone(), {
        let open = format!("@put-file:{open}");
        let chunk = format!(
            "@file-chunk:{}",
            serde_json::json!({
                "transfer_id": transfer_id,
                "offset": 0,
                "data": BASE64.encode(first_chunk),
            })
        );
        move |lane| {
            let opened = lane.request(&open, CONNECT).expect("open must be answered");
            assert!(opened.contains("\"written\""), "{opened}");
            let accepted = lane
                .request(&chunk, CONNECT)
                .expect("chunk must be answered");
            assert!(accepted.contains("\"written\""), "{accepted}");
        }
    });
    first.expect("the aborted attempt must at least run");
    first_serve.abort();

    // 会话与半成品此刻都留在 daemon 侧: 客户端没来得及 cancel, 这正是"被中止的 lane"。
    // 端点本身不重启 —— 判据要求的是"不重启 daemon 也能恢复", 这里连进程都没换。
    let staged: Vec<u64> = std::fs::read_dir(dir.join(".rdog-partial"))
        .expect("the daemon keeps the partial under .rdog-partial")
        .map(|entry| {
            entry
                .expect("partial entry")
                .metadata()
                .expect("metadata")
                .len()
        })
        .collect();
    assert_eq!(
        staged,
        vec![100_000],
        "第一次尝试必须留下 100000 字节的可续半成品"
    );

    // 第二次尝试: 同一条 (目标, 本地, 远端) 复用同一个 transfer_id。
    let ids = TransferIdStore::at(dir.join("ids"));
    ids.seed(
        "loopback",
        &local,
        &remote.display().to_string(),
        &transfer_id,
    );
    let second_serve = serve_real_daemon_lane(&rt, &server, Arc::clone(&admission));
    let remote_text = remote.display().to_string();
    let evidence_out = dir.join("bulk-path.json");
    let receipt = with_bulk_lane_at(client_config_for(&key_file), addr.clone(), {
        let ids = ids;
        let local = local.clone();
        move |lane| {
            let exchange_peer = iroh_exchange(lane, 20_000);
            let mut recorder = BulkPathRecorder::new(
                "lane-abort-retry".to_string(),
                crate::bulk_path::PathCapability::PATH_AWARE_CHECKED_PER_CHUNK,
                Some(evidence_out),
            );
            run_put(
                &exchange_peer,
                &mut recorder,
                &ids,
                "loopback",
                &local,
                &remote_text,
                false,
                None,
            )
        }
    });
    second_serve.abort();

    let receipt = receipt
        .map_err(|err| err.to_string())
        .expect("the resumed attempt must run")
        .expect("the resumed attempt must commit");
    assert_eq!(receipt.transfer_id, transfer_id);
    assert_eq!(
        receipt.resume_honored,
        Some(true),
        "被打断的 lane 之后重跑必须真的续上 (收到 {receipt:?})"
    );
    assert_eq!(std::fs::read(&remote).expect("landed file"), payload);

    crate::control_file_transfer::forget_sessions_for_tests(&[&transfer_id]);
    rt.block_on(async {
        let _ = timeout(CONNECT, server.close()).await;
    });
    rt.shutdown_background();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn same_owner_token_new_lane_resumes_while_old_lane_is_still_alive() {
    use crate::transfer_cli::{iroh_exchange, LineExchange, TransferIdStore};
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use std::sync::mpsc;

    let dir = std::env::temp_dir().join(format!("rdog-lane-live-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key_file = dir.join("client.key");
    let local = dir.join("source.bin");
    let remote = dir.join("landed.bin");
    let payload: Vec<u8> = (0..400_000u32).map(|byte| (byte % 251) as u8).collect();
    std::fs::write(&local, &payload).unwrap();
    let sha = format!("{:x}", Sha256::digest(&payload));
    let transfer_id = format!("rai526-live-{}", uuid::Uuid::new_v4());
    let first_chunk_len = 100_000;
    let ids = TransferIdStore::at(dir.join("ids"));
    let token = ids.owner().to_owned();
    let remote_text = remote.display().to_string();
    ids.seed("loopback", &local, &remote_text, &transfer_id);

    let rt = runtime().unwrap();
    let server_key = SecretKey::generate();
    let (server, addr) = rt.block_on(async {
        let server = endpoint(
            server_key.clone(),
            Some("127.0.0.1:0".parse().unwrap()),
            TEST_ALPN,
            None,
        )
        .await
        .unwrap();
        let addr = server.addr();
        (server, addr)
    });
    let admission = loopback_admission(&dir, server_key.public());

    // 第一条 lane 用同一客户端身份 (同 peer) 的 TCP 准入替身保持 OwnerLease 活着:
    // 真 iroh 1.4.1 的同一对 endpoint 多连接共用一套 remote path 选择, 两条真 lane
    // 同时在线时第二条会被采样成 selected=false (与本票的 owner 逻辑无关)。这里仍走
    // 真 `serve_admitted` → `serve_lane` → `serve_bulk_request` 与会话表, 第二条 lane
    // 走真 quinn 流, 覆盖的是同 peer 新 lane 在旧 lease 未释放时续传。
    let first_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let first_addr = first_listener.local_addr().unwrap();
    let first_client_key = SecretKey::from_bytes(&[7u8; 32]);
    let first_session = uuid::Uuid::new_v4().to_string();
    let first_grant = admission::SignedGrant::issue(
        &first_client_key,
        server_key.public(),
        &first_session,
        super::utc_ms(),
        Duration::from_secs(60),
    )
    .unwrap();
    let first_handshake =
        serde_json::to_string(&super::Handshake::Admit { grant: first_grant }).unwrap();

    let (first_opened_tx, first_opened_rx) = mpsc::channel::<()>();
    let (release_first_tx, release_first_rx) = mpsc::channel::<()>();
    let (first_done_tx, first_done_rx) = mpsc::channel::<()>();
    let first_admission = Arc::clone(&admission);
    let first_peer = first_client_key.public();
    let first_server = std::thread::spawn(move || {
        let (stream, _) = first_listener.accept().unwrap();
        let transport = ControlTransport::from_tcp_stream(stream).unwrap();
        let sampler =
            PathSampler::script_with_relay(vec![crate::bulk_path::PathClass::Direct], vec![None]);
        let mut gate = BulkPathGate::new(ADMITTED_LANE_PATH_CAPABILITY);
        let result = serve_admitted(
            transport,
            first_peer,
            "loopback-tcp",
            first_admission,
            &sampler,
            &mut gate,
            None,
        );
        let _ = first_done_tx.send(());
        result
    });

    let first_remote = remote_text.clone();
    let first_source = local.display().to_string();
    let first_token = token.clone();
    let first_id = transfer_id.clone();
    let first_sha = sha.clone();
    let first_payload = payload.clone();
    let first_client = std::thread::spawn(move || {
        use std::io::{BufRead as _, BufReader, Write as _};
        let stream = std::net::TcpStream::connect(first_addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        writeln!(writer, "{first_handshake}").unwrap();
        writer.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.contains("admitted"), "{line}");
        let open = serde_json::json!({
            "transfer_id": first_id,
            "owner_token": first_token,
            "attempt_id": "first-lane",
            "path": first_remote,
            "size": first_payload.len(),
            "sha256": first_sha,
            "resume": false,
        });
        writeln!(writer, "@put-file:{open}").unwrap();
        writer.flush().unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        let opened: Value = serde_json::from_str(
            line.trim()
                .strip_prefix("@response ")
                .unwrap_or(line.trim()),
        )
        .unwrap();
        assert_eq!(opened.get("state").and_then(Value::as_str), Some("open"));
        let chunk = serde_json::json!({
            "transfer_id": first_id,
            "owner_token": first_token,
            "offset": 0,
            "data": BASE64.encode(&first_payload[..first_chunk_len]),
        });
        writeln!(writer, "@file-chunk:{chunk}").unwrap();
        writer.flush().unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        let accepted: Value = serde_json::from_str(
            line.trim()
                .strip_prefix("@response ")
                .unwrap_or(line.trim()),
        )
        .unwrap();
        assert_eq!(
            accepted.get("written").and_then(Value::as_u64),
            Some(first_chunk_len as u64)
        );
        first_opened_tx.send(()).unwrap();
        // 保持旧 lane 的准入会话与 OwnerLease 活着, 直到新 lane 接管同一逻辑作业。
        release_first_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("first lane release");
        let late_open = serde_json::json!({
            "transfer_id": first_id,
            "owner_token": first_token,
            "path": first_remote,
            "size": first_payload.len(),
            "sha256": first_sha,
            "resume": true,
        });
        let late_other_open = serde_json::json!({
            "transfer_id": first_id,
            "owner_token": first_token,
            "path": format!("{first_remote}.other"),
            "size": first_payload.len(),
            "sha256": first_sha,
            "resume": true,
        });
        let late_get = serde_json::json!({
            "transfer_id": first_id,
            "owner_token": first_token,
            "path": first_source,
        });
        let late_chunk = serde_json::json!({
            "transfer_id": first_id,
            "owner_token": first_token,
            "offset": first_chunk_len,
            "data": BASE64.encode(&first_payload[first_chunk_len..first_chunk_len + 64]),
        });
        let late_end = serde_json::json!({
            "transfer_id": first_id,
            "owner_token": first_token,
            "sha256": first_sha,
        });
        let late_cancel = serde_json::json!({
            "transfer_id": first_id,
            "owner_token": first_token,
        });
        for request in [
            format!("@put-file:{late_open}"),
            format!("@put-file:{late_other_open}"),
            format!("@get-file:{late_get}"),
            format!("@file-chunk:{late_chunk}"),
            format!("@file-end:{late_end}"),
            format!("@file-cancel:{late_cancel}"),
        ] {
            writeln!(writer, "{request}").unwrap();
            writer.flush().unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("file_transfer_owner_mismatch"), "{line}");
        }
        drop(writer);
        drop(reader);
    });
    first_opened_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("first lane must open and move bytes");

    let second_serve = serve_real_daemon_lane(&rt, &server, Arc::clone(&admission));
    let second_cfg = client_config_for(&key_file);
    let second_addr = addr.clone();
    let second_remote = remote_text.clone();
    let second_token = token.clone();
    let second_id = transfer_id.clone();
    let second_sha = sha.clone();
    let second_payload = payload.clone();
    let foreign_token = format!("{}:foreign", std::process::id());
    let second_result = with_bulk_lane_at(second_cfg, second_addr, move |lane| {
        lane.set_owner_token(second_token.clone());
        let exchange = iroh_exchange(lane, 20_000);

        // 同一 peer 的另一作业 (不同 token) 不能取消 / 抢占旧 lane 的会话。
        let foreign_cancel = serde_json::json!({
            "transfer_id": second_id,
            "owner_token": foreign_token,
        });
        let refused_cancel = exchange
            .request(&format!("@file-cancel:{foreign_cancel}"))
            .expect_err("foreign token must not cancel the owner's session");
        assert!(
            refused_cancel
                .to_string()
                .contains("file_transfer_owner_mismatch"),
            "{refused_cancel}"
        );
        let listed = exchange.request("@file-list").expect("list");
        assert!(
            listed
                .get("transfers")
                .and_then(Value::as_array)
                .is_some_and(|entries| entries.iter().any(|entry| {
                    entry["transfer_id"] == second_id.as_str()
                        && entry["written"].as_u64() == Some(first_chunk_len as u64)
                })),
            "old lane session must stay intact: {listed:?}"
        );

        // 同一 token 的新 lane 在旧 lane 还活着时接手并续传。
        let open = serde_json::json!({
            "transfer_id": second_id,
            "owner_token": second_token,
            "attempt_id": "second-lane",
            "path": second_remote,
            "size": second_payload.len(),
            "sha256": second_sha,
            "resume": true,
        });
        let opened = exchange
            .request(&format!("@put-file:{open}"))
            .expect("same-token new lane must resume while old lane owns the session");
        assert_eq!(opened.get("state").and_then(Value::as_str), Some("resumed"));
        assert_eq!(
            opened.get("written").and_then(Value::as_u64),
            Some(first_chunk_len as u64)
        );

        // 放掉旧 lane 的连接, 等它的 serve_admitted 返回 (OwnerLease drop); 新 lane 已被
        // 接管, 旧 lease 的 drop 不得清掉新 lease。
        release_first_tx.send(()).unwrap();
        first_client.join().unwrap();
        first_done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("old lane must finish and drop its OwnerLease");

        // 旧 lane 已退, 但新 lane 已接管租约: 另一 token 换新 id 同路径仍被 conflict 拒。
        let foreign_open = serde_json::json!({
            "transfer_id": format!("{second_id}-foreign"),
            "owner_token": format!("{}:foreign", std::process::id()),
            "path": second_remote,
            "size": second_payload.len(),
            "sha256": second_sha,
            "resume": false,
        });
        let refused_open = exchange
            .request(&format!("@put-file:{foreign_open}"))
            .expect_err("foreign token on the same path must be refused");
        assert!(
            refused_open
                .to_string()
                .contains("file_transfer_owner_conflict"),
            "{refused_open}"
        );

        let chunk = serde_json::json!({
            "transfer_id": second_id,
            "owner_token": second_token,
            "offset": first_chunk_len,
            "data": BASE64.encode(&second_payload[first_chunk_len..]),
        });
        let accepted = exchange
            .request(&format!("@file-chunk:{chunk}"))
            .expect("new lane must keep writing after old lane dropped");
        assert_eq!(
            accepted.get("written").and_then(Value::as_u64),
            Some(second_payload.len() as u64)
        );
        let end = serde_json::json!({
            "transfer_id": second_id,
            "owner_token": second_token,
            "sha256": second_sha,
        });
        let committed = exchange
            .request(&format!("@file-end:{end}"))
            .expect("new lane must commit");
        assert_eq!(
            committed.get("state").and_then(Value::as_str),
            Some("committed")
        );
        assert_eq!(
            committed.get("sha256").and_then(Value::as_str),
            Some(second_sha.as_str())
        );
        committed
    });
    let committed = second_result
        .map_err(|err| err.to_string())
        .expect("second lane ran");
    assert_eq!(
        committed.get("state").and_then(Value::as_str),
        Some("committed")
    );
    assert_eq!(std::fs::read(&remote).unwrap(), payload);

    let first_outcome = first_server.join().expect("first daemon lane thread");
    // 客户端先断之后 TCP 替身收尾的 shutdown 在 macOS 上会回 ENOTCONN; 不是 lane 的结论。
    assert!(
        first_outcome.is_ok()
            || matches!(&first_outcome, Err(err) if err.kind() == std::io::ErrorKind::NotConnected),
        "first daemon lane failed: {first_outcome:?}"
    );
    second_serve.abort();
    crate::control_file_transfer::forget_sessions_for_tests(&[&transfer_id]);
    let _ = ids.remove("loopback", &local, &remote_text);
    rt.block_on(async {
        let _ = timeout(CONNECT, server.close()).await;
    });
    rt.shutdown_background();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restart_on_new_lane_cancels_while_previous_lane_is_alive() {
    use crate::transfer_cli::{iroh_exchange, run_put, BulkPathRecorder, TransferIdStore};
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use sha2::{Digest, Sha256};
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!("rdog-lane-restart-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key_file = dir.join("client.key");
    let local = dir.join("source.bin");
    let remote = dir.join("landed.bin");
    let payload: Vec<u8> = (0..400_000u32).map(|byte| (byte % 251) as u8).collect();
    std::fs::write(&local, &payload).unwrap();
    let sha = format!("{:x}", Sha256::digest(&payload));
    let transfer_id = format!("rai526-restart-{}", uuid::Uuid::new_v4());
    let remote_text = remote.display().to_string();
    let store_dir = dir.join("ids");
    let previous_store = TransferIdStore::at(store_dir.clone());
    previous_store.seed("loopback", &local, &remote_text, &transfer_id);
    let token = previous_store.owner().to_owned();
    assert!(previous_store.release_lease("loopback", &local, &remote_text));
    let next_store = TransferIdStore::at(store_dir);
    assert_eq!(
        next_store.resolve_owner_token("loopback", &local, &remote_text),
        token
    );

    let rt = runtime().unwrap();
    let server_key = SecretKey::generate();
    let (server, addr) = rt.block_on(async {
        let server = endpoint(
            server_key.clone(),
            Some("127.0.0.1:0".parse().unwrap()),
            TEST_ALPN,
            None,
        )
        .await
        .unwrap();
        let addr = server.addr();
        (server, addr)
    });
    let admission = loopback_admission(&dir, server_key.public());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let first_addr = listener.local_addr().unwrap();
    let first_key = SecretKey::from_bytes(&[7u8; 32]);
    let first_grant = admission::SignedGrant::issue(
        &first_key,
        server_key.public(),
        &uuid::Uuid::new_v4().to_string(),
        super::utc_ms(),
        Duration::from_secs(60),
    )
    .unwrap();
    let first_admission = Arc::clone(&admission);
    let first_server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let transport = ControlTransport::from_tcp_stream(stream).unwrap();
        let sampler =
            PathSampler::script_with_relay(vec![crate::bulk_path::PathClass::Direct], vec![None]);
        let mut gate = BulkPathGate::new(ADMITTED_LANE_PATH_CAPABILITY);
        serve_admitted(
            transport,
            first_key.public(),
            "loopback-tcp",
            first_admission,
            &sampler,
            &mut gate,
            None,
        )
    });
    let stream = std::net::TcpStream::connect(first_addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let mut request = |message: &str| {
        writeln!(writer, "{message}").unwrap();
        writer.flush().unwrap();
        let mut response = String::new();
        reader.read_line(&mut response).unwrap();
        response
    };
    let handshake = serde_json::to_string(&super::Handshake::Admit { grant: first_grant }).unwrap();
    assert!(request(&handshake).contains("admitted"));
    let open = serde_json::json!({
        "transfer_id": transfer_id, "owner_token": token, "path": remote_text,
        "size": payload.len(), "sha256": sha, "resume": false,
    });
    assert!(request(&format!("@put-file:{open}")).contains("\"state\":\"open\""));
    let chunk = serde_json::json!({
        "transfer_id": transfer_id, "owner_token": token,
        "offset": 0, "data": BASE64.encode(&payload[..100_000]),
    });
    assert!(request(&format!("@file-chunk:{chunk}")).contains("\"written\":100000"));

    let second_serve = serve_real_daemon_lane(&rt, &server, Arc::clone(&admission));
    let next_token = token.clone();
    let next_local = local.clone();
    let next_remote = remote_text.clone();
    let receipt = with_bulk_lane_at(client_config_for(&key_file), addr, move |lane| {
        lane.set_owner_token(next_token);
        let exchange = iroh_exchange(lane, 20_000);
        let mut recorder = BulkPathRecorder::new(
            "lane-restart".to_string(),
            crate::bulk_path::PathCapability::PATH_AWARE_CHECKED_PER_CHUNK,
            None,
        );
        run_put(
            &exchange,
            &mut recorder,
            &next_store,
            "loopback",
            &next_local,
            &next_remote,
            true,
            None,
        )
    })
    .map_err(|err| err.to_string())
    .expect("new iroh lane must run")
    .expect("restart must cancel the old holder and commit");
    assert_ne!(receipt.transfer_id, transfer_id);
    assert_eq!(receipt.sha256, sha);
    assert_eq!(std::fs::read(&remote).unwrap(), payload);
    let late_cancel = serde_json::json!({"transfer_id": transfer_id, "owner_token": token});
    assert!(
        request(&format!("@file-cancel:{late_cancel}")).contains("file_transfer_owner_mismatch")
    );
    assert!(request(&format!("@put-file:{open}")).contains("file_transfer_owner_mismatch"));
    drop(request);
    drop(writer);
    drop(reader);
    let first_result = first_server.join().unwrap();
    assert!(
        first_result.is_ok()
            || matches!(first_result, Err(err) if err.kind() == std::io::ErrorKind::NotConnected)
    );
    second_serve.abort();
    crate::control_file_transfer::forget_sessions_for_tests(&[&transfer_id]);
    rt.block_on(async {
        let _ = timeout(CONNECT, server.close()).await;
    });
    rt.shutdown_background();
    let _ = std::fs::remove_dir_all(&dir);
}
