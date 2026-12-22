use std::{
    net::{SocketAddr, TcpListener},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

use super::{
    remove_member_snapshot, state_file_path, write_snapshot, ForwardReadyFrame, ForwardRunEnd,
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
    Running,
    Stopping(Result<ForwardRunEnd, String>),
}

pub(super) struct PendingMember {
    pub(super) deadline: Instant,
    pub(super) ready: ForwardReadyFrame,
    pub(super) snapshot: String,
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
        if let Err(err) = publish_snapshots(&members) {
            *phase = GroupPhase::Stopping(Err(err));
            return None;
        }
        let ready = members
            .into_iter()
            .map(|member| member.ready.clone())
            .collect();
        *phase = GroupPhase::Running;
        Some(ready)
    }

    pub(super) fn is_running(&self) -> bool {
        matches!(*self.phase.lock().unwrap(), GroupPhase::Running)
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
            GroupPhase::Running if expected => *phase = GroupPhase::Stopping(Ok(end)),
            GroupPhase::Running => {
                *phase = GroupPhase::Stopping(Err(format!(
                    "forward group member {listen}: {}",
                    end.describe()
                )));
            }
            GroupPhase::Stopping(_) => {}
        }
    }
}

fn publish_snapshots(members: &[&PendingMember]) -> Result<(), String> {
    let check = || {
        if let Some(member) = members.iter().find(|member| !member.can_start()) {
            return Err(format!(
                "forward group member {} ended during startup",
                member.ready.listen
            ));
        }
        Ok(())
    };
    check()?;
    let result = members
        .iter()
        .try_for_each(|member| {
            let path = state_file_path(&member.ready.forward_id);
            write_snapshot(&path, &member.snapshot).map_err(|err| {
                format!(
                    "cannot write forward group snapshot {}: {err}",
                    path.display()
                )
            })
        })
        .and_then(|()| check());
    if result.is_err() {
        for member in members {
            remove_member_snapshot(&member.ready.forward_id);
        }
    }
    result
}
