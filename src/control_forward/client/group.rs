use std::{
    fs, io,
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

use super::{
    stage_snapshot, state_dir, stop_marker_path, unix_now_ms, write_snapshot, ForwardReadyFrame,
    ForwardRunEnd, ForwardSnapshot, SnapshotSource,
};

pub(crate) struct GroupMember {
    pub(crate) listener: TcpListener,
    pub(crate) group: Arc<ForwardGroup>,
    pub(crate) index: usize,
}

pub(crate) struct ForwardGroup {
    pub(crate) id: String,
    phase: Mutex<GroupPhase>,
}

enum GroupPhase {
    Starting(Vec<Option<PendingMember>>),
    Running(Vec<SnapshotSource>),
    Stopping(Result<ForwardRunEnd, String>),
}

pub(super) struct PendingMember {
    pub(super) deadline: Instant,
    pub(super) ready: ForwardReadyFrame,
    pub(super) snapshot: SnapshotSource,
    pub(super) control_lost: Arc<AtomicBool>,
    pub(super) remote_closed: Arc<Mutex<Option<String>>>,
}

impl PendingMember {
    fn can_start(&self) -> bool {
        Instant::now() < self.deadline
            && !self.control_lost.load(Ordering::SeqCst)
            && self.remote_closed.lock().unwrap().is_none()
    }
}

impl ForwardGroup {
    pub(crate) fn new(count: usize) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            phase: Mutex::new(GroupPhase::Starting((0..count).map(|_| None).collect())),
        }
    }

    pub(super) fn ready(&self, index: usize, member: PendingMember) {
        if let GroupPhase::Starting(members) = &mut *self.phase.lock().unwrap() {
            members[index] = Some(member);
        }
    }

    pub(crate) fn start_if_ready(&self) -> Option<Vec<ForwardReadyFrame>> {
        let mut phase = self.phase.lock().unwrap();
        let GroupPhase::Starting(members) = &*phase else {
            return None;
        };
        let members = members
            .iter()
            .map(Option::as_ref)
            .collect::<Option<Vec<_>>>()?;
        if let Err(err) = self.publish_initial(&members) {
            *phase = GroupPhase::Stopping(Err(format!("cannot start forward group: {err}")));
            return None;
        }
        let ready = members.iter().map(|member| member.ready.clone()).collect();
        *phase = GroupPhase::Running(
            members
                .iter()
                .map(|member| member.snapshot.clone())
                .collect(),
        );
        Some(ready)
    }

    fn publish_initial(&self, members: &[&PendingMember]) -> io::Result<()> {
        let instance = &members[0].ready.daemon_instance_id;
        if instance.is_none()
            || members
                .iter()
                .any(|member| &member.ready.daemon_instance_id != instance)
        {
            return Err(io::Error::other(
                "missing or mismatched daemon_instance_id across group; pin the target to one daemon and upgrade any old target daemon",
            ));
        }
        let path = group_snapshot_path(&self.id)?;
        let rows = sample_rows(members.iter().map(|member| &member.snapshot));
        let check = || {
            if let Some(member) = members.iter().find(|member| !member.can_start()) {
                return Err(io::Error::other(format!(
                    "member {} ended during startup",
                    member.ready.listen
                )));
            }
            if rows[0].is_stale(unix_now_ms()) {
                return Err(io::Error::other("initial group snapshot is stale"));
            }
            Ok(())
        };
        check()?;
        let staged = stage_snapshot(&path, &rows)?;
        check()?;
        fs::rename(staged, path)?;
        check()
    }

    pub(crate) fn sample(&self) -> io::Result<()> {
        let rows = match &*self.phase.lock().unwrap() {
            GroupPhase::Running(sources) => sample_rows(sources.iter()),
            _ => return Ok(()),
        };
        write_snapshot(&group_snapshot_path(&self.id)?, &rows)
    }

    pub(crate) fn close_requested(&self) -> bool {
        stop_marker_path(&self.id).exists()
    }

    pub(crate) fn remove_snapshot(&self) {
        if let Ok(path) = group_snapshot_path(&self.id) {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_file(path.with_extension("json.tmp"));
            let _ = fs::remove_file(stop_marker_path(&self.id));
        }
    }

    pub(super) fn is_running(&self) -> bool {
        matches!(*self.phase.lock().unwrap(), GroupPhase::Running(_))
    }

    pub(super) fn is_stopping(&self) -> bool {
        matches!(*self.phase.lock().unwrap(), GroupPhase::Stopping(_))
    }

    pub(crate) fn outcome(&self) -> Option<Result<ForwardRunEnd, String>> {
        match &*self.phase.lock().unwrap() {
            GroupPhase::Stopping(result) => Some(result.clone()),
            _ => None,
        }
    }

    pub(crate) fn stop(&self, result: Result<ForwardRunEnd, String>) {
        let mut phase = self.phase.lock().unwrap();
        if !matches!(*phase, GroupPhase::Stopping(_)) {
            *phase = GroupPhase::Stopping(result);
        }
    }

    pub(super) fn member_ended(&self, listen: SocketAddr, end: ForwardRunEnd) {
        let mut phase = self.phase.lock().unwrap();
        let expected = match &end {
            ForwardRunEnd::Requested { .. } => true,
            ForwardRunEnd::RemoteClosed { reason } => reason == "ttl_expired",
            ForwardRunEnd::ControlLost => false,
        };
        match &*phase {
            GroupPhase::Starting(_) => {
                *phase = GroupPhase::Stopping(Err(format!(
                    "forward group member {listen} ended during startup: {}",
                    end.describe()
                )));
            }
            GroupPhase::Running(_) if expected => *phase = GroupPhase::Stopping(Ok(end)),
            GroupPhase::Running(_) => {
                *phase = GroupPhase::Stopping(Err(format!(
                    "forward group member {listen}: {}",
                    end.describe()
                )));
            }
            GroupPhase::Stopping(_) => {}
        }
    }
}

fn sample_rows<'a>(sources: impl Iterator<Item = &'a SnapshotSource>) -> Vec<ForwardSnapshot> {
    let now = unix_now_ms();
    sources.map(|source| source.sample(now)).collect()
}

pub(super) fn group_snapshot_path(id: &str) -> io::Result<PathBuf> {
    Ok(state_dir()?.join(format!("{id}.group")))
}

pub(super) fn read_group_snapshot(path: &Path, now: u128) -> Option<Vec<ForwardSnapshot>> {
    let id = path.file_stem()?.to_str()?;
    let data = fs::read(path).ok()?;
    let rows: Vec<ForwardSnapshot> = serde_json::from_slice(&data).ok()?;
    let first = rows.first()?;
    if rows.iter().any(|row| {
        row.group_id.as_deref() != Some(id)
            || row.pid != first.pid
            || row.sampled_at_unix_ms != first.sampled_at_unix_ms
    }) {
        return None;
    }
    if first.is_stale(now) {
        if !crate::transfer_cli::owner_pid_alive(first.pid) {
            let _ = fs::remove_file(path);
            let _ = fs::remove_file(path.with_extension("json.tmp"));
            let _ = fs::remove_file(path.with_extension("stop"));
        }
        return None;
    }
    Some(rows)
}
