use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::{json, Value};

#[path = "support/child_guard.rs"]
mod child_guard;
#[path = "support/rdog_binary.rs"]
mod rdog_binary;
#[path = "support/test_ports.rs"]
mod test_ports;

const TIMEOUT: Duration = Duration::from_secs(15);

fn spawn_daemon(home: &Path, port: u16) -> child_guard::ChildGuard {
    let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
    let child = Command::new(rdog_binary::rdog_binary_path_with_override(&[
        "RDOG_TEST_FORWARD_BINARY",
    ]))
    .args(["daemon", "--transport", "tcp"])
    .current_dir(home)
    .env("HOME", home)
    .env("USERPROFILE", home)
    .env("RDOG_DAEMON_FOREGROUND", "1")
    .env("RDOG_ZENOH__ENABLED", "false")
    .env("RDOG_OBSERVATION__DURABLE_ENABLED", "false")
    .env("RDOG_OUTBOUND__ENABLED", "false")
    .env("RDOG_INBOUND__ENABLED", "true")
    .env("RDOG_INBOUND__HOST", "127.0.0.1")
    .env("RDOG_INBOUND__PORT", port.to_string())
    .env("RDOG_INBOUND__SHELL", shell)
    .env("RDOG_INBOUND__MODE", "control")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .spawn()
    .expect("start daemon");
    child_guard::ChildGuard::new(child)
}

fn connect_daemon(port: u16, daemon: &mut child_guard::ChildGuard) -> TcpStream {
    let deadline = Instant::now() + TIMEOUT;
    let addr = (Ipv4Addr::LOCALHOST, port).into();
    loop {
        if let Ok(socket) = TcpStream::connect_timeout(&addr, Duration::from_millis(100)) {
            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
            socket.set_write_timeout(Some(TIMEOUT)).unwrap();
            return socket;
        }
        assert!(
            daemon.try_wait().unwrap().is_none(),
            "daemon exited during startup"
        );
        assert!(Instant::now() < deadline, "daemon did not listen on {addr}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn accept_target(target: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match target.accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(TIMEOUT)).unwrap();
                socket.set_write_timeout(Some(TIMEOUT)).unwrap();
                return socket;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("target accept failed: {err}"),
        }
    }
}

fn frame(control: &mut BufReader<TcpStream>, name: &str) -> Value {
    let mut line = String::new();
    control.read_line(&mut line).expect("read control frame");
    let (kind, json) = line
        .split_once(' ')
        .unwrap_or_else(|| panic!("wanted {name}, got {line:?}"));
    assert_eq!(kind, name);
    serde_json::from_str(json).expect("frame JSON")
}

#[test]
fn forward_credit_pauses_one_stream_and_allows_control_and_other_streams() {
    let home = tempfile::tempdir().unwrap();
    let port = test_ports::allocate_tcp_port();
    let mut daemon = spawn_daemon(home.path(), port);
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    target.set_nonblocking(true).unwrap();
    let mut control = BufReader::new(connect_daemon(port, &mut daemon));
    let remote = target.local_addr().unwrap().to_string();
    writeln!(control.get_mut(), "@forward:{}", json!({"remote": remote})).unwrap();
    let ready = frame(&mut control, "@forward-ready");
    let id = ready["forward_id"].as_str().unwrap();
    let offer = json!({"forward_id": id, "chunks": 2});
    writeln!(control.get_mut(), "@forward-credit {offer}").unwrap();
    assert_eq!(frame(&mut control, "@forward-credit"), offer);

    for stream_id in [1, 2] {
        let connect = json!({"forward_id": id, "stream_id": stream_id});
        writeln!(control.get_mut(), "@forward-connect {connect}").unwrap();
        assert_eq!(
            frame(&mut control, "@forward-connected")["stream_id"],
            stream_id
        );
    }
    let mut slow = accept_target(&target);
    let mut parallel = accept_target(&target);
    let payload: Vec<u8> = (0_u32..32_768).flat_map(u32::to_be_bytes).collect();
    slow.write_all(&payload).unwrap();
    let mut received = Vec::new();
    for _ in 0..2 {
        let data = frame(&mut control, "@forward-data");
        assert_eq!(data["stream_id"], 1);
        received.extend(BASE64.decode(data["data"].as_str().unwrap()).unwrap());
    }

    writeln!(control.get_mut(), "@ping#7").unwrap();
    assert_eq!(frame(&mut control, "@response")["value"]["pong"], true);
    let upload = json!({"forward_id": id, "stream_id": 2, "encoding": "base64", "data": "AAEC"});
    writeln!(control.get_mut(), "@forward-data {upload}").unwrap();
    let mut bytes = [0; 3];
    parallel.read_exact(&mut bytes).unwrap();
    assert_eq!(bytes, [0, 1, 2]);
    assert_eq!(
        frame(&mut control, "@forward-credit"),
        json!({"forward_id": id, "stream_id": 2, "chunks": 1})
    );
    parallel.write_all(b"parallel").unwrap();
    let data = frame(&mut control, "@forward-data");
    assert_eq!(data["stream_id"], 2);
    assert_eq!(
        BASE64.decode(data["data"].as_str().unwrap()).unwrap(),
        b"parallel"
    );

    let grant = json!({"forward_id": id, "stream_id": 1, "chunks": 1});
    writeln!(control.get_mut(), "@forward-credit {grant}").unwrap();
    let data = frame(&mut control, "@forward-data");
    assert_eq!(data["stream_id"], 1);
    received.extend(BASE64.decode(data["data"].as_str().unwrap()).unwrap());
    assert!(payload.starts_with(&received));
    assert!(received.len() < payload.len());

    let close = json!({"forward_id": id});
    writeln!(control.get_mut(), "@forward-close:{close}").unwrap();
    assert_eq!(
        frame(&mut control, "@forward-closed")["reason"],
        "client_close"
    );
    for stream in [&mut slow, &mut parallel] {
        match stream.read(&mut bytes) {
            Ok(0) => {}
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
            result => panic!("expected target socket to close, got {result:?}"),
        }
    }
    writeln!(control.get_mut(), "@ping#8").unwrap();
    assert_eq!(frame(&mut control, "@response")["value"]["pong"], true);
    let client = Command::new(rdog_binary::rdog_binary_path())
        .args([
            "forward",
            "--transport",
            "tcp",
            "--json",
            "--ttl",
            "15s",
            &format!("127.0.0.1:{port}"),
            "--listen",
            &format!("127.0.0.1:{}", test_ports::allocate_tcp_port()),
            &remote,
        ])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start forward client");
    let mut client = child_guard::ChildGuard::new(client);
    let mut receipt = String::new();
    BufReader::new(client.stdout.take().unwrap())
        .read_line(&mut receipt)
        .unwrap();
    let receipt: Value = serde_json::from_str(&receipt).expect("client receipt");
    let id = receipt["forward_id"].as_str().unwrap();
    let mut pair = TcpStream::connect(receipt["listen"].as_str().unwrap()).unwrap();
    let mut service = accept_target(&target);
    pair.set_read_timeout(Some(TIMEOUT)).unwrap();
    service.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut buffer = vec![0; 32 * 1024];
    service.write_all(&payload[..32 * 1024]).unwrap();
    pair.read_exact(&mut buffer).unwrap();
    assert_eq!(buffer, payload[..32 * 1024]);
    pair.write_all(&payload[..32 * 1024]).unwrap();
    service.read_exact(&mut buffer).unwrap();
    assert_eq!(buffer, payload[..32 * 1024]);
    let mut close = Command::new(rdog_binary::rdog_binary_path())
        .args(["forward", "--close", id])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let exited = Instant::now() + TIMEOUT;
    while close.as_mut().unwrap().try_wait().unwrap().is_none() && Instant::now() < exited {
        thread::sleep(Duration::from_millis(20));
    }
    let status = close
        .unwrap()
        .try_wait()
        .unwrap()
        .expect("forward --close should finish");
    assert!(status.success());
    assert_eq!(client.wait().unwrap().code(), Some(0));
    drop(pair);
    drop(service);
    let mut path_ok = false;
    for entry in std::fs::read_dir(home.path().join(".rdog").join("forward")).unwrap() {
        if entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".json")
        {
            path_ok = true;
        }
    }
    assert!(!path_ok);
}
