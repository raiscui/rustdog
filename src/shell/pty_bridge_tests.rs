use super::{
    bridge_attached_pty_session, bridge_attached_pty_session_inner, PtyBridgeIo, PtyBridgeSession,
    PtyBridgeTransport,
};
use crate::{
    control_frames::{ControlFrame, PtyResizeFrame, PtyStdinFrame},
    control_protocol::{PtyAttachRequest, PtyOpenRequest},
    pty_control::{
        attach_active_pty_session, close_active_pty_session, open_attached_pty_session,
        render_pty_close_line, render_pty_detach_line, AttachedPtySession,
    },
};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use std::{
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

struct Fixture {
    dir: PathBuf,
    session_id: Option<String>,
    pid: Option<u32>,
}

impl Fixture {
    fn open() -> (Self, AttachedPtySession) {
        let dir = std::env::temp_dir().join(format!("rdog-pty-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let mut fixture = Self {
            dir,
            session_id: None,
            pid: None,
        };
        let program = r#"
import os, sys
from pathlib import Path
root = Path(sys.argv[1])
assert os.isatty(0)
(root / "pid").write_text(str(os.getpid()))
for line in sys.stdin:
    command = line.rstrip("\r\n")
    if command == "fixture-exit":
        sys.exit(23)
    if command == "fixture-check":
        (root / "checked").touch()
"#;
        let session = open_attached_pty_session(PtyOpenRequest {
            cmd: "/usr/bin/python3".into(),
            args: vec![
                "-c".into(),
                program.into(),
                fixture.dir.to_string_lossy().into_owned(),
            ],
            cols: 80,
            rows: 24,
        })
        .unwrap();
        fixture.session_id = Some(session.session_id().into());
        let pid = wait_for(|| {
            fs::read_to_string(fixture.dir.join("pid"))
                .ok()?
                .parse::<u32>()
                .ok()
        })
        .expect("fixture must start in a PTY");
        fixture.pid = Some(pid);
        assert!(proc_path(pid).exists());
        (fixture, session)
    }

    fn pid(&self) -> u32 {
        self.pid.expect("fixture pid registered")
    }

    fn alive(&self) -> bool {
        proc_path(self.pid()).exists()
    }

    fn expect_reaped(&self) {
        assert!(
            wait_for(|| (!self.alive()).then_some(())).is_some(),
            "fixture pid={} still exists after bridge returned",
            self.pid()
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(id) = self.session_id.as_deref() {
            if self.pid.is_none() || self.alive() {
                if let Err(err) = close_active_pty_session(id) {
                    eprintln!("fixture PTY {id} could not be closed: {err}");
                }
                if self.pid.is_some() && wait_for(|| (!self.alive()).then_some(())).is_none() {
                    eprintln!("fixture pid={} did not exit during cleanup", self.pid());
                }
            }
        }
        if let Err(err) = fs::remove_dir_all(&self.dir) {
            eprintln!("fixture directory cleanup failed: {err}");
        }
    }
}

fn proc_path(pid: u32) -> PathBuf {
    Path::new("/proc").join(pid.to_string())
}

fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(value) = check() {
            return Some(value);
        }
        thread::sleep(Duration::from_millis(5));
    }
    None
}

struct MemoryBridge<R, W> {
    read: R,
    write: W,
}

impl<R, W> PtyBridgeIo for MemoryBridge<R, W>
where
    R: FnMut() -> io::Result<Option<String>>,
    W: FnMut(&str) -> io::Result<()>,
{
    fn read_message(&mut self) -> io::Result<Option<String>> {
        (self.read)()
    }
    fn write_message(&mut self, message: &str) -> io::Result<()> {
        (self.write)(message)
    }
}

struct TimeoutBridge<R, W> {
    read: R,
    write: W,
    timeout_results: VecDeque<io::Result<()>>,
    timeout_calls: Vec<Option<Duration>>,
}

impl<R, W> PtyBridgeIo for TimeoutBridge<R, W>
where
    R: FnMut() -> io::Result<Option<String>>,
    W: FnMut(&str) -> io::Result<()>,
{
    fn read_message(&mut self) -> io::Result<Option<String>> {
        (self.read)()
    }
    fn write_message(&mut self, message: &str) -> io::Result<()> {
        (self.write)(message)
    }
}

impl<R, W> PtyBridgeTransport for TimeoutBridge<R, W>
where
    R: FnMut() -> io::Result<Option<String>>,
    W: FnMut(&str) -> io::Result<()>,
{
    fn set_bridge_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.timeout_calls.push(timeout);
        match self.timeout_results.pop_front() {
            Some(result) => result,
            None => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultyCall {
    SendStdin,
    Resize,
    Close,
    Detach,
}

struct FaultySession {
    inner: AttachedPtySession,
    fault_call: FaultyCall,
    fault_kind: io::ErrorKind,
    fault_message: &'static str,
}

impl FaultySession {
    fn new(
        inner: AttachedPtySession,
        fault_call: FaultyCall,
        fault_kind: io::ErrorKind,
        fault_message: &'static str,
    ) -> Self {
        Self {
            inner,
            fault_call,
            fault_kind,
            fault_message,
        }
    }

    fn injected(&self, call: FaultyCall) -> io::Result<()> {
        if self.fault_call == call {
            Err(io::Error::new(self.fault_kind, self.fault_message))
        } else {
            Ok(())
        }
    }

    fn inner_mut(&mut self) -> &mut AttachedPtySession {
        &mut self.inner
    }
}

impl PtyBridgeSession for FaultySession {
    fn session_id(&self) -> &str {
        self.inner.session_id()
    }
    fn try_recv_frame(&mut self) -> Result<ControlFrame, std::sync::mpsc::TryRecvError> {
        self.inner.try_recv_frame()
    }
    fn send_stdin_bytes(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.injected(FaultyCall::SendStdin)?;
        self.inner.send_stdin_bytes(bytes)
    }
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.injected(FaultyCall::Resize)?;
        self.inner.resize(cols, rows)
    }
    fn close(&self, reason: &str) -> io::Result<()> {
        self.injected(FaultyCall::Close)?;
        self.inner.close(reason)
    }
    fn detach(&self, reason: &str) -> io::Result<()> {
        self.injected(FaultyCall::Detach)?;
        self.inner.detach(reason)
    }
    fn disconnect(&self) {
        self.inner.disconnect();
    }
}

fn first_message_error(session: &mut impl PtyBridgeSession, message: String) -> io::Error {
    let mut pending = Some(message);
    bridge_attached_pty_session_inner(
        &mut MemoryBridge {
            read: move || -> io::Result<Option<String>> {
                match pending.take() {
                    Some(message) => Ok(Some(message)),
                    None => panic!("bridge must return after the first message error"),
                }
            },
            write: |_: &str| -> io::Result<()> { Ok(()) },
        },
        session,
    )
    .unwrap_err()
}

#[test]
fn timeout_setup_failure_reaps_attached_child() {
    let (fixture, mut session) = Fixture::open();
    let (other, mut healthy) = Fixture::open();
    let mut transport = TimeoutBridge {
        read: || -> io::Result<Option<String>> {
            panic!("timeout setup failure must return before any read")
        },
        write: |_: &str| -> io::Result<()> {
            panic!("timeout setup failure must return before any write")
        },
        timeout_results: VecDeque::from(vec![Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "injected timeout setup failure",
        ))]),
        timeout_calls: Vec::new(),
    };
    let error = bridge_attached_pty_session(&mut transport, &mut session).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(error.to_string(), "injected timeout setup failure");
    assert_eq!(
        transport.timeout_calls,
        vec![Some(Duration::from_millis(25))]
    );
    disconnected_exit(&mut session, &fixture);
    assert!(other.alive());
    terminal_exit(&mut healthy, &other);
}

#[test]
fn stdin_frame_send_failure_reaps_attached_child() {
    let (fixture, session) = Fixture::open();
    let message = PtyStdinFrame {
        session_id: session.session_id().to_owned(),
        data: BASE64_STANDARD.encode(b"fixture-check\n"),
    }
    .to_wire_message();
    let mut session = FaultySession::new(
        session,
        FaultyCall::SendStdin,
        io::ErrorKind::Other,
        "injected stdin-frame send failure",
    );
    let error = first_message_error(&mut session, message);
    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert_eq!(error.to_string(), "injected stdin-frame send failure");
    disconnected_exit(session.inner_mut(), &fixture);
}

#[test]
fn plain_message_send_failure_reaps_attached_child() {
    let (fixture, session) = Fixture::open();
    let mut session = FaultySession::new(
        session,
        FaultyCall::SendStdin,
        io::ErrorKind::Other,
        "injected plain-message send failure",
    );
    let error = first_message_error(&mut session, "fixture-check".to_owned());
    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert_eq!(error.to_string(), "injected plain-message send failure");
    disconnected_exit(session.inner_mut(), &fixture);
}

#[test]
fn resize_failure_reaps_attached_child() {
    let (fixture, session) = Fixture::open();
    let message = PtyResizeFrame {
        session_id: session.session_id().to_owned(),
        cols: 100,
        rows: 40,
    }
    .to_wire_message();
    let mut session = FaultySession::new(
        session,
        FaultyCall::Resize,
        io::ErrorKind::InvalidInput,
        "injected resize failure",
    );
    let error = first_message_error(&mut session, message);
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(error.to_string(), "injected resize failure");
    disconnected_exit(session.inner_mut(), &fixture);
}

#[test]
fn close_command_failure_reaps_attached_child() {
    let (fixture, session) = Fixture::open();
    let message = render_pty_close_line(session.session_id()).unwrap();
    let mut session = FaultySession::new(
        session,
        FaultyCall::Close,
        io::ErrorKind::BrokenPipe,
        "injected close failure",
    );
    let error = first_message_error(&mut session, message);
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(error.to_string(), "injected close failure");
    disconnected_exit(session.inner_mut(), &fixture);
}

#[test]
fn detach_command_failure_reaps_attached_child() {
    let (fixture, session) = Fixture::open();
    let message = render_pty_detach_line(session.session_id()).unwrap();
    let mut session = FaultySession::new(
        session,
        FaultyCall::Detach,
        io::ErrorKind::ConnectionAborted,
        "injected detach failure",
    );
    let error = first_message_error(&mut session, message);
    assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    assert_eq!(error.to_string(), "injected detach failure");
    disconnected_exit(session.inner_mut(), &fixture);
}

#[test]
fn malformed_stdin_frame_reaps_attached_child() {
    let (fixture, mut session) = Fixture::open();
    let error = first_message_error(&mut session, "@pty-stdin {not-json".to_owned());
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    disconnected_exit(&mut session, &fixture);
}

#[test]
fn close_message_reaps_attached_child() {
    let (fixture, mut session) = Fixture::open();
    let close_line = render_pty_close_line(session.session_id()).unwrap();
    let mut pending = Some(close_line);
    let deadline = Instant::now() + Duration::from_secs(2);
    bridge_attached_pty_session_inner(
        &mut MemoryBridge {
            read: move || -> io::Result<Option<String>> {
                if let Some(message) = pending.take() {
                    return Ok(Some(message));
                }
                assert!(
                    Instant::now() < deadline,
                    "close produced no terminal frame"
                );
                thread::sleep(Duration::from_millis(2));
                Err(io::ErrorKind::WouldBlock.into())
            },
            write: |_: &str| -> io::Result<()> { Ok(()) },
        },
        &mut session,
    )
    .unwrap();
    fixture.expect_reaped();
}

#[test]
fn detach_message_releases_attached_child_for_reattach() {
    let (fixture, mut session) = Fixture::open();
    let detach_line = render_pty_detach_line(session.session_id()).unwrap();
    let mut pending = Some(detach_line);
    let mut saw_detached = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    bridge_attached_pty_session_inner(
        &mut MemoryBridge {
            read: move || -> io::Result<Option<String>> {
                if let Some(message) = pending.take() {
                    return Ok(Some(message));
                }
                assert!(
                    Instant::now() < deadline,
                    "detach produced no detached frame"
                );
                thread::sleep(Duration::from_millis(2));
                Err(io::ErrorKind::WouldBlock.into())
            },
            write: |line: &str| -> io::Result<()> {
                if let ControlFrame::PtyDetached(frame) =
                    ControlFrame::parse_inbound_result_message(line)?
                {
                    saw_detached = true;
                    assert_eq!(frame.reason, "owner_detach");
                }
                Ok(())
            },
        },
        &mut session,
    )
    .unwrap();
    assert!(saw_detached);
    assert!(fixture.alive());
    let session_id = session.session_id().to_owned();
    drop(session);
    let mut reattached = attach_active_pty_session(PtyAttachRequest {
        session_id,
        cols: 80,
        rows: 24,
    })
    .unwrap()
    .expect("detached child still attachable");
    terminal_exit(&mut reattached, &fixture);
}

fn injected_read_failure(session: &mut AttachedPtySession) -> io::Error {
    bridge_attached_pty_session_inner(
        &mut MemoryBridge {
            read: || Err(io::ErrorKind::ConnectionAborted.into()),
            write: |_: &str| Ok(()),
        },
        session,
    )
    .unwrap_err()
}

fn terminal_exit(session: &mut AttachedPtySession, fixture: &Fixture) {
    session
        .send_stdin_bytes(b"fixture-exit\n".to_vec())
        .unwrap();
    let mut terminal = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    bridge_attached_pty_session_inner(
        &mut MemoryBridge {
            read: || {
                assert!(
                    Instant::now() < deadline,
                    "normal exit didn't produce a terminal frame"
                );
                thread::sleep(Duration::from_millis(2));
                Err(io::ErrorKind::WouldBlock.into())
            },
            write: |line: &str| {
                if let ControlFrame::PtyExit(frame) =
                    ControlFrame::parse_inbound_result_message(line)?
                {
                    assert!(terminal.replace((frame.exit_code, frame.reason)).is_none());
                }
                Ok(())
            },
        },
        session,
    )
    .unwrap();
    assert_eq!(terminal, Some((23, "process_exit".into())));
    fixture.expect_reaped();
    eprintln!(
        "fixture pid={} terminal=@pty-exit exit_code=23 process_exit",
        fixture.pid()
    );
}

fn disconnected_exit(session: &mut AttachedPtySession, fixture: &Fixture) {
    fixture.expect_reaped();
    let frame = wait_for(|| {
        while let Ok(frame) = session.try_recv_frame() {
            if let ControlFrame::PtyClosed(frame) = frame {
                return Some(frame);
            }
        }
        None
    })
    .expect("runtime must report a closed terminal state");
    assert_eq!(frame.reason, "control_disconnect");
    assert_eq!(frame.session_id, session.session_id());
    eprintln!(
        "fixture pid={} terminal=@pty-closed reason=control_disconnect",
        fixture.pid()
    );
}

#[test]
fn read_error_reaps_attached_child() {
    let (fixture, mut session) = Fixture::open();
    assert_eq!(
        injected_read_failure(&mut session).kind(),
        io::ErrorKind::ConnectionAborted
    );
    disconnected_exit(&mut session, &fixture);
}

#[test]
fn write_error_reaps_attached_child() {
    let (fixture, mut session) = Fixture::open();
    let error = bridge_attached_pty_session_inner(
        &mut MemoryBridge {
            read: || panic!("write failure must precede any read"),
            write: |_: &str| Err(io::ErrorKind::BrokenPipe.into()),
        },
        &mut session,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    disconnected_exit(&mut session, &fixture);
}

#[test]
fn non_tcp_write_error_reaps_attached_child() {
    let (fixture, mut session) = Fixture::open();
    let error = bridge_attached_pty_session_inner(
        &mut MemoryBridge {
            read: || panic!("ready frame must precede first read"),
            write: |_: &str| Err(io::ErrorKind::BrokenPipe.into()),
        },
        &mut session,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    disconnected_exit(&mut session, &fixture);
}

#[test]
fn disconnect_does_not_reap_parallel_child() {
    let (fixture, mut broken) = Fixture::open();
    let (other, mut healthy) = Fixture::open();
    assert_eq!(
        injected_read_failure(&mut broken).kind(),
        io::ErrorKind::ConnectionAborted
    );
    disconnected_exit(&mut broken, &fixture);
    assert!(other.alive());
    eprintln!(
        "parallel fixture pid={} still alive after pid={} was reaped",
        other.pid(),
        fixture.pid()
    );
    terminal_exit(&mut healthy, &other);
}

#[test]
fn detach_ack_write_failure_does_not_reap_detached_child() {
    let (fixture, mut original) = Fixture::open();
    original.detach("owner_detach").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let error = bridge_attached_pty_session_inner(
        &mut MemoryBridge {
            read: || {
                assert!(Instant::now() < deadline, "no detached frame");
                thread::sleep(Duration::from_millis(2));
                Err(io::ErrorKind::WouldBlock.into())
            },
            write: |line: &str| {
                if matches!(
                    ControlFrame::parse_inbound_result_message(line)?,
                    ControlFrame::PtyDetached(_)
                ) {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Ok(())
            },
        },
        &mut original,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    let session_id = original.session_id().to_owned();
    drop(original);
    let mut reattached = attach_active_pty_session(PtyAttachRequest {
        session_id,
        cols: 80,
        rows: 24,
    })
    .unwrap()
    .expect("detached child still attachable");
    assert!(fixture.alive());
    eprintln!(
        "fixture pid={} detached child survived, reattached same process",
        fixture.pid()
    );
    terminal_exit(&mut reattached, &fixture);
}

#[test]
fn disconnect_from_old_owner_does_not_reap_reattached_child() {
    let (fixture, mut original) = Fixture::open();
    original.detach("owner_detach").unwrap();
    wait_for(|| {
        while let Ok(frame) = original.try_recv_frame() {
            if matches!(frame, ControlFrame::PtyDetached(_)) {
                return Some(());
            }
        }
        None
    })
    .expect("original owner must detach");

    let mut reattached = attach_active_pty_session(PtyAttachRequest {
        session_id: original.session_id().to_owned(),
        cols: 80,
        rows: 24,
    })
    .unwrap()
    .expect("same PTY must attach to a new owner");
    original.disconnect();
    reattached
        .send_stdin_bytes(b"fixture-check\n".to_vec())
        .unwrap();
    wait_for(|| fixture.dir.join("checked").is_file().then_some(()))
        .expect("the same child must process input after its old owner's disconnect");
    assert!(fixture.alive());

    reattached.disconnect();
    disconnected_exit(&mut reattached, &fixture);
}

#[test]
fn ordinary_nonzero_exit_keeps_explicit_terminal_frame() {
    let (fixture, mut session) = Fixture::open();
    terminal_exit(&mut session, &fixture);
}
