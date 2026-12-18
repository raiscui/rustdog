//! bulk 会话的 owner 租约 (RAI-526)。
//!
//! 一条 `@put-file` / `@get-file` 会话属于逻辑 owner: iroh 准入 lane 默认用对端
//! EndpointId + 准入租约 session id; 请求带 `owner_token` 时用对端 EndpointId + token
//! (同一逻辑传输在新 lane 上重拨 / 切 relay / 新进程接管仍相等)。同键的其他所有者只能
//! 等这条会话完成或退出: 续传/分块/提交/读取/取消都要过 owner 校验, 不能凭 transfer_id
//! 把别人的在途会话取消。通用 TCP/WebSocket/Zenoh 命令没有连接级身份, 传 `None`
//! (旧行为不变)。
//!
//! 租约同时记当前 lane holder: `OwnerLease` drop 时只把 holder 仍是本 lane 的会话标成
//! 无主 (保留半成品), 不误清已被同一逻辑 owner 新 lane 接管的租约; 下一条 lane 续传即可接手。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static NEXT_LANE_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct LaneState {
    generation: u64,
    superseded_transfers: Mutex<HashMap<String, HashSet<String>>>,
}

/// 会话所有者身份, lane 身份附带只在本 daemon 进程内有效的准入顺序。
#[derive(Debug, Clone)]
pub(crate) struct TransferOwner {
    identity: String,
    lane: Option<Arc<LaneState>>,
}

impl PartialEq for TransferOwner {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity
    }
}

impl Eq for TransferOwner {}

impl TransferOwner {
    pub(crate) fn new(owner: impl Into<String>) -> Self {
        Self {
            identity: owner.into(),
            lane: None,
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.identity
    }

    /// iroh lane 的默认 owner / holder 身份: 对端 endpoint id + 准入租约 session id。
    pub(crate) fn iroh(peer: impl std::fmt::Display, lease: &str) -> Self {
        Self {
            identity: format!("iroh:{peer}:{lease}"),
            lane: Some(Arc::new(LaneState {
                generation: NEXT_LANE_GENERATION.fetch_add(1, Ordering::Relaxed),
                superseded_transfers: Mutex::new(HashMap::new()),
            })),
        }
    }

    /// 同一对端下的逻辑作业身份: 保留 `iroh:<peer>` 前缀, 以对端自己生成的
    /// `owner_token` 替换 lane 租约 id —— 新 lane (重拨 / 切 relay) 凭同一 token
    /// 仍是同一逻辑传输, 另一作业或另一对端仍不同。
    pub(crate) fn with_token(&self, token: &str) -> Self {
        let identity = match self.identity.rsplit_once(':') {
            Some((scope, _)) => format!("{scope}:{token}"),
            None => format!("{}:{token}", self.identity),
        };
        Self::new(identity)
    }

    pub(super) fn supersedes(&self, previous: &Self) -> bool {
        match (&self.lane, &previous.lane) {
            (Some(current), Some(previous)) => current.generation > previous.generation,
            _ => false,
        }
    }

    pub(super) fn mark_superseded(&self, owner: &Self, transfer_id: &str) {
        if let Some(lane) = &self.lane {
            lane.superseded_transfers
                .lock()
                .expect("lane superseded table poisoned")
                .entry(owner.identity.clone())
                .or_default()
                .insert(transfer_id.to_owned());
        }
    }

    pub(super) fn was_superseded(&self, owner: Option<&Self>, transfer_id: &str) -> bool {
        self.lane.as_ref().zip(owner).is_some_and(|(lane, owner)| {
            lane.superseded_transfers
                .lock()
                .expect("lane superseded table poisoned")
                .get(owner.as_str())
                .is_some_and(|transfers| transfers.contains(transfer_id))
        })
    }
}

/// 一个所有者在一次 lane 生命周期内的租约。drop 时释放该所有者名下仍活跃的会话
/// (只清 owner, 不删半成品, 供下一条 lane 续传接手)。
pub(crate) struct OwnerLease {
    owner: TransferOwner,
}

impl OwnerLease {
    pub(crate) fn new(owner: TransferOwner) -> Self {
        Self { owner }
    }
}

impl Drop for OwnerLease {
    fn drop(&mut self) {
        let released = super::release_owner_sessions(&self.owner);
        if released > 0 {
            log::info!(
                "文件传输 owner 租约释放: owner={} sessions={released}",
                self.owner.as_str()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{OwnerLease, TransferOwner};
    use crate::control_file_transfer::{
        execute_file_cancel_for_owner, execute_file_cancel_leased, execute_file_chunk_for_owner,
        execute_file_chunk_leased, execute_file_end_for_owner, execute_file_end_leased,
        execute_file_list, execute_file_read_for_owner, execute_get_file_for_owner,
        execute_put_file_for_owner, execute_put_file_leased,
    };
    use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::path::{Path, PathBuf};
    use std::sync::{mpsc, Arc, Barrier};
    use uuid::Uuid;

    fn unique_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rdog-owner-lease-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn json_error(result: std::io::Result<Value>) -> String {
        match result {
            Ok(value) => panic!("expected error, got {value}"),
            Err(err) => err.to_string(),
        }
    }

    fn payload_open(id: &str, target: &Path, data: &[u8], resume: bool) -> String {
        json!({
            "transfer_id": id,
            "path": target.to_string_lossy(),
            "size": data.len() as u64,
            "sha256": format!("{:x}", Sha256::digest(data)),
            "resume": resume,
        })
        .to_string()
    }

    fn payload_chunk(id: &str, offset: u64, bytes: &[u8]) -> String {
        json!({
            "transfer_id": id,
            "offset": offset,
            "data": BASE64_STANDARD.encode(bytes),
        })
        .to_string()
    }

    fn payload_end(id: &str, data: &[u8]) -> String {
        json!({
            "transfer_id": id,
            "sha256": format!("{:x}", Sha256::digest(data)),
        })
        .to_string()
    }

    fn payload_id(id: &str) -> String {
        json!({ "transfer_id": id }).to_string()
    }

    #[test]
    fn owner_can_drive_own_session_and_foreign_owner_is_rejected() {
        let (_table, _table_guard) = super::super::isolated_test_transfers();
        let dir = unique_dir("auth");
        let target = dir.join("auth.bin");
        let id = format!("owner-auth-{}", Uuid::new_v4());
        let owner_a = TransferOwner::new(format!("test:a:{}", Uuid::new_v4()));
        let owner_b = TransferOwner::new(format!("test:b:{}", Uuid::new_v4()));
        let data = b"owner-lease-authorization".to_vec();

        let opened =
            execute_put_file_for_owner(&payload_open(&id, &target, &data, false), Some(&owner_a))
                .unwrap();
        assert_eq!(opened["state"], "open");
        execute_file_chunk_for_owner(&payload_chunk(&id, 0, &data[..8]), Some(&owner_a)).unwrap();

        let cancel_err = json_error(execute_file_cancel_for_owner(
            &payload_id(&id),
            Some(&owner_b),
        ));
        assert!(
            cancel_err.contains("file_transfer_owner_mismatch"),
            "{cancel_err}"
        );
        let chunk_err = json_error(execute_file_chunk_for_owner(
            &payload_chunk(&id, 8, &data[8..]),
            Some(&owner_b),
        ));
        assert!(
            chunk_err.contains("file_transfer_owner_mismatch"),
            "{chunk_err}"
        );
        let end_err = json_error(execute_file_end_for_owner(
            &payload_end(&id, &data),
            Some(&owner_b),
        ));
        assert!(
            end_err.contains("file_transfer_owner_mismatch"),
            "{end_err}"
        );
        let resume_err = json_error(execute_put_file_for_owner(
            &payload_open(&id, &target, &data, true),
            Some(&owner_b),
        ));
        assert!(
            resume_err.contains("file_transfer_owner_mismatch"),
            "{resume_err}"
        );
        let legacy_cancel_err = json_error(execute_file_cancel_for_owner(&payload_id(&id), None));
        assert!(
            legacy_cancel_err.contains("file_transfer_owner_mismatch"),
            "{legacy_cancel_err}"
        );

        let listed = execute_file_list().unwrap();
        let entry = listed["transfers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["transfer_id"] == id.as_str())
            .expect("foreign cancel must not remove the owner's session");
        assert_eq!(entry["written"], 8);

        execute_file_chunk_for_owner(&payload_chunk(&id, 8, &data[8..]), Some(&owner_a)).unwrap();
        let committed =
            execute_file_end_for_owner(&payload_end(&id, &data), Some(&owner_a)).unwrap();
        assert_eq!(committed["state"], "committed");
        assert_eq!(std::fs::read(&target).unwrap(), data);

        let own_id = format!("owner-own-cancel-{}", Uuid::new_v4());
        let own_target = dir.join("own-cancel.bin");
        execute_put_file_for_owner(
            &payload_open(&own_id, &own_target, &data, false),
            Some(&owner_a),
        )
        .unwrap();
        execute_file_chunk_for_owner(&payload_chunk(&own_id, 0, &data[..4]), Some(&owner_a))
            .unwrap();
        let cancelled =
            execute_file_cancel_for_owner(&payload_id(&own_id), Some(&owner_a)).unwrap();
        assert_eq!(cancelled["state"], "cancelled");
        assert_eq!(cancelled["partial_removed"], true);
        let reopened = execute_put_file_for_owner(
            &payload_open(&own_id, &own_target, &data, false),
            Some(&owner_a),
        )
        .unwrap();
        assert_eq!(reopened["state"], "open");
        execute_file_cancel_for_owner(&payload_id(&own_id), Some(&owner_a)).unwrap();

        let get_id = format!("owner-get-{}", Uuid::new_v4());
        let get_payload = json!({
            "transfer_id": get_id,
            "path": target.to_string_lossy(),
        })
        .to_string();
        execute_get_file_for_owner(&get_payload, Some(&owner_a)).unwrap();
        let read_payload = json!({
            "transfer_id": get_id,
            "offset": 0,
            "length": 1024,
        })
        .to_string();
        let read_err = json_error(execute_file_read_for_owner(&read_payload, Some(&owner_b)));
        assert!(
            read_err.contains("file_transfer_owner_mismatch"),
            "{read_err}"
        );
        let read = execute_file_read_for_owner(&read_payload, Some(&owner_a)).unwrap();
        assert_eq!(read["eof"], true);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_same_key_foreign_owner_is_refused_while_owner_completes() {
        let (table, _table_guard) = super::super::isolated_test_transfers();
        let dir = unique_dir("concurrent");
        let target = dir.join("shared.bin");
        let id_a = format!("owner-concurrent-a-{}", Uuid::new_v4());
        let id_b = format!("owner-concurrent-b-{}", Uuid::new_v4());
        let owner_a = TransferOwner::new(format!("test:a:{}", Uuid::new_v4()));
        let owner_b = TransferOwner::new(format!("test:b:{}", Uuid::new_v4()));
        let data: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        let split = data.len() / 2;

        let opened =
            execute_put_file_for_owner(&payload_open(&id_a, &target, &data, false), Some(&owner_a))
                .unwrap();
        assert_eq!(opened["state"], "open");
        execute_file_chunk_for_owner(&payload_chunk(&id_a, 0, &data[..split]), Some(&owner_a))
            .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = mpsc::channel();
        let b_barrier = Arc::clone(&barrier);
        let b_table = table;
        let b_target = target.clone();
        let b_id_a = id_a.clone();
        let b_id_b = id_b.clone();
        let b_data = data.clone();
        let b_owner = owner_b.clone();
        let foreign = std::thread::spawn(move || {
            let _b_table_guard = super::super::install_test_transfers(b_table);
            b_barrier.wait();
            let cancel_err = json_error(execute_file_cancel_for_owner(
                &payload_id(&b_id_a),
                Some(&b_owner),
            ));
            let open_new_err = json_error(execute_put_file_for_owner(
                &payload_open(&b_id_b, &b_target, &b_data, false),
                Some(&b_owner),
            ));
            tx.send((cancel_err, open_new_err)).unwrap();
        });
        barrier.wait();
        execute_file_chunk_for_owner(
            &payload_chunk(&id_a, split as u64, &data[split..]),
            Some(&owner_a),
        )
        .unwrap();
        let (cancel_err, open_new_err) = rx.recv().unwrap();
        foreign.join().unwrap();

        let committed =
            execute_file_end_for_owner(&payload_end(&id_a, &data), Some(&owner_a)).unwrap();
        assert_eq!(committed["state"], "committed");
        assert_eq!(committed["sha256"], format!("{:x}", Sha256::digest(&data)));
        assert!(
            cancel_err.contains("file_transfer_owner_mismatch"),
            "foreign cancel must be refused: {cancel_err}"
        );
        assert!(
            open_new_err.contains("file_transfer_owner_conflict"),
            "foreign new id on the same key must be refused: {open_new_err}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), data);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_exit_releases_lease_so_next_owner_can_take_over() {
        let (_table, _table_guard) = super::super::isolated_test_transfers();
        let dir = unique_dir("release");
        let target = dir.join("takeover.bin");
        let id = format!("owner-release-{}", Uuid::new_v4());
        let owner_a = TransferOwner::new(format!("test:a:{}", Uuid::new_v4()));
        let owner_b = TransferOwner::new(format!("test:b:{}", Uuid::new_v4()));
        let data = b"takeover-after-owner-exit".to_vec();
        let split = 10;
        execute_put_file_for_owner(&payload_open(&id, &target, &data, false), Some(&owner_a))
            .unwrap();
        execute_file_chunk_for_owner(&payload_chunk(&id, 0, &data[..split]), Some(&owner_a))
            .unwrap();

        let lease = OwnerLease::new(owner_a.clone());
        let refused = json_error(execute_file_cancel_for_owner(
            &payload_id(&id),
            Some(&owner_b),
        ));
        assert!(
            refused.contains("file_transfer_owner_mismatch"),
            "{refused}"
        );
        drop(lease);

        let resumed =
            execute_put_file_for_owner(&payload_open(&id, &target, &data, true), Some(&owner_b))
                .unwrap();
        assert_eq!(resumed["state"], "resumed");
        assert_eq!(resumed["written"], split as u64);
        execute_file_chunk_for_owner(
            &payload_chunk(&id, split as u64, &data[split..]),
            Some(&owner_b),
        )
        .unwrap();
        let committed =
            execute_file_end_for_owner(&payload_end(&id, &data), Some(&owner_b)).unwrap();
        assert_eq!(committed["state"], "committed");
        assert_eq!(std::fs::read(&target).unwrap(), data);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_logical_owner_new_lane_resumes_while_old_lane_is_still_leased() {
        let (_table, _table_guard) = super::super::isolated_test_transfers();
        let dir = unique_dir("cross-lane");
        let target = dir.join("cross-lane.bin");
        let id = format!("owner-cross-lane-{}", Uuid::new_v4());
        let logical = TransferOwner::iroh("peer-a", "job-token");
        let old_lane = TransferOwner::iroh("peer-a", &Uuid::new_v4().to_string());
        let new_lane = TransferOwner::iroh("peer-a", &Uuid::new_v4().to_string());
        let other_job = logical.with_token("other-job-token");
        let other_peer = TransferOwner::iroh("peer-b", "job-token");
        assert_ne!(logical, other_job);
        assert_ne!(logical, other_peer);
        assert_ne!(old_lane, new_lane);

        let data: Vec<u8> = (0..(64 * 1024)).map(|i| (i % 251) as u8).collect();
        let split = data.len() / 2;
        execute_put_file_leased(
            &payload_open(&id, &target, &data, false),
            Some(&logical),
            Some(&old_lane),
        )
        .unwrap();
        execute_file_chunk_leased(
            &payload_chunk(&id, 0, &data[..split]),
            Some(&logical),
            Some(&old_lane),
        )
        .unwrap();
        let old_lease = OwnerLease::new(old_lane.clone());

        // 另一作业 (同 peer 不同 token) 与另一 peer (同 token) 都过不了 owner 校验。
        for foreign in [&other_job, &other_peer] {
            let cancel_err = json_error(execute_file_cancel_leased(
                &payload_id(&id),
                Some(foreign),
                Some(foreign),
            ));
            assert!(
                cancel_err.contains("file_transfer_owner_mismatch"),
                "{cancel_err}"
            );
            let resume_err = json_error(execute_put_file_leased(
                &payload_open(&id, &target, &data, true),
                Some(foreign),
                Some(foreign),
            ));
            assert!(
                resume_err.contains("file_transfer_owner_mismatch"),
                "{resume_err}"
            );
        }

        // 同一逻辑作业的新 lane (重拨 / 切 relay) 在旧 lane 的租约还活着时接管并续传。
        let resumed = execute_put_file_leased(
            &payload_open(&id, &target, &data, true),
            Some(&logical),
            Some(&new_lane),
        )
        .unwrap();
        assert_eq!(resumed["state"], "resumed");
        assert_eq!(resumed["written"], split as u64);

        let partial = super::super::staging_path(&target).unwrap();
        let before = std::fs::read(&partial).unwrap();
        for error in [
            json_error(execute_file_chunk_leased(
                &payload_chunk(&id, split as u64, &data[split..]),
                Some(&logical),
                Some(&old_lane),
            )),
            json_error(execute_file_end_leased(
                &payload_end(&id, &data),
                Some(&logical),
                Some(&old_lane),
            )),
            json_error(execute_file_cancel_leased(
                &payload_id(&id),
                Some(&logical),
                Some(&old_lane),
            )),
        ] {
            assert!(error.contains("file_transfer_owner_mismatch"), "{error}");
        }
        assert_eq!(std::fs::read(&partial).unwrap(), before);
        // 旧 lane 迟到的 drop 只按 holder 释放, 不得清掉新 lane 的租约。
        drop(old_lease);
        execute_file_chunk_leased(
            &payload_chunk(&id, split as u64, &data[split..]),
            Some(&logical),
            Some(&new_lane),
        )
        .unwrap();
        let committed =
            execute_file_end_leased(&payload_end(&id, &data), Some(&logical), Some(&new_lane))
                .unwrap();
        assert_eq!(committed["state"], "committed");
        assert_eq!(std::fs::read(&target).unwrap(), data);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn superseded_download_lane_cannot_read_or_release_new_holder() {
        let (_table, _guard) = super::super::isolated_test_transfers();
        let dir = unique_dir("read-cross-lane");
        let source = dir.join("source.bin");
        let data = b"download after takeover";
        std::fs::write(&source, data).unwrap();
        let id = format!("owner-read-{}", Uuid::new_v4());
        let logical = TransferOwner::iroh("peer", "job");
        let old = TransferOwner::iroh("peer", "old-lane");
        let new = TransferOwner::iroh("peer", "new-lane");
        let open = json!({"transfer_id": id, "path": source}).to_string();
        super::super::execute_get_file_leased(&open, Some(&logical), Some(&old)).unwrap();
        let old_lease = OwnerLease::new(old.clone());
        super::super::execute_get_file_leased(&open, Some(&logical), Some(&new)).unwrap();
        let read = json!({"transfer_id": id, "offset": 0, "length": 1024}).to_string();
        let err = json_error(super::super::execute_file_read_leased(
            &read,
            Some(&logical),
            Some(&old),
        ));
        assert!(err.contains("file_transfer_owner_mismatch"), "{err}");
        drop(old_lease);
        let result =
            super::super::execute_file_read_leased(&read, Some(&logical), Some(&new)).unwrap();
        assert_eq!(result["eof"], true);
        assert_eq!(
            BASE64_STANDARD
                .decode(result["data"].as_str().unwrap())
                .unwrap(),
            data
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lane_handoff_restart_cancels_from_newer_lane_and_fences_old() {
        let (_table, _guard) = super::super::isolated_test_transfers();
        let dir = unique_dir("restart-handoff");
        let target = dir.join("target.bin");
        let id = format!("handoff-restart-{}", Uuid::new_v4());
        let old = TransferOwner::iroh("peer", "old-lane");
        let new = TransferOwner::iroh("peer", "new-lane");
        let old_owner = old.with_token("same-job");
        let new_owner = new.with_token("same-job");
        let data = b"restart original data";
        execute_put_file_leased(
            &payload_open(&id, &target, data, false),
            Some(&old_owner),
            Some(&old),
        )
        .unwrap();
        execute_file_chunk_leased(
            &payload_chunk(&id, 0, &data[..6]),
            Some(&old_owner),
            Some(&old),
        )
        .unwrap();
        let old_lease = OwnerLease::new(old.clone());
        let cancelled = execute_file_cancel_leased(&payload_id(&id), Some(&new_owner), Some(&new))
            .expect("a later lane of the same job must be able to restart");
        assert_eq!(cancelled["state"], "cancelled");
        let stale = json_error(execute_put_file_leased(
            &payload_open(&id, &target, data, true),
            Some(&old_owner),
            Some(&old),
        ));
        assert!(stale.contains("file_transfer_owner_mismatch"), "{stale}");
        let other_job = old.with_token("other-job");
        execute_put_file_leased(
            &payload_open(&id, &target, data, false),
            Some(&other_job),
            Some(&old),
        )
        .expect("a different logical job can reuse the id on the same lane");
        execute_file_cancel_leased(&payload_id(&id), Some(&other_job), Some(&old)).unwrap();
        drop(old_lease);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lane_handoff_rejects_older_open_before_mutating_any_session() {
        let (_table, _guard) = super::super::isolated_test_transfers();
        let dir = unique_dir("stale-open");
        let target = dir.join("target.bin");
        let other = dir.join("other.bin");
        std::fs::write(&other, b"download source").unwrap();
        let id = format!("handoff-open-{}", Uuid::new_v4());
        let old = TransferOwner::iroh("peer", "old-lane");
        let new = TransferOwner::iroh("peer", "new-lane");
        let logical = old.with_token("same-job");
        let data = b"original bytes preserved";
        execute_put_file_leased(
            &payload_open(&id, &target, data, false),
            Some(&logical),
            Some(&old),
        )
        .unwrap();
        execute_file_chunk_leased(
            &payload_chunk(&id, 0, &data[..8]),
            Some(&logical),
            Some(&old),
        )
        .unwrap();
        let old_lease = OwnerLease::new(old.clone());
        let resumed = execute_put_file_leased(
            &payload_open(&id, &target, data, true),
            Some(&logical),
            Some(&new),
        )
        .unwrap();
        assert_eq!(resumed["written"], 8);
        for result in [
            execute_put_file_leased(
                &payload_open(&id, &target, b"wrong", true),
                Some(&logical),
                Some(&old),
            ),
            execute_put_file_leased(
                &payload_open(&id, &other, data, true),
                Some(&logical),
                Some(&old),
            ),
            super::super::execute_get_file_leased(
                &json!({"transfer_id":id,"path":other}).to_string(),
                Some(&logical),
                Some(&old),
            ),
            execute_file_cancel_leased(&payload_id(&id), Some(&logical), Some(&old)),
        ] {
            let error = json_error(result);
            assert!(error.contains("file_transfer_owner_mismatch"), "{error}");
        }
        drop(old_lease);
        execute_file_chunk_leased(
            &payload_chunk(&id, 8, &data[8..]),
            Some(&logical),
            Some(&new),
        )
        .unwrap();
        let result =
            execute_file_end_leased(&payload_end(&id, data), Some(&logical), Some(&new)).unwrap();
        assert_eq!(result["sha256"], format!("{:x}", Sha256::digest(data)));
        assert_eq!(std::fs::read(&target).unwrap(), data);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn id_store_owner_lease_rejects_foreign_overwrite_until_release() {
        let dir = unique_dir("store");
        let store_dir = dir.join("bulk-transfer-ids");
        let store_a = crate::transfer_cli::TransferIdStore::at(store_dir.clone());
        let store_b = crate::transfer_cli::TransferIdStore::at(store_dir);
        let local = dir.join("local.bin");
        let (target, remote) = ("target-a", "/tmp/remote.bin");
        assert_ne!(store_a.owner(), store_b.owner());

        assert!(store_a.put(target, &local, remote, "id-a"));
        assert_eq!(store_a.get(target, &local, remote).as_deref(), Some("id-a"));
        assert_eq!(
            store_a.lease_holder(target, &local, remote).as_deref(),
            Some(store_a.owner())
        );

        assert!(!store_b.put(target, &local, remote, "id-b"));
        assert_eq!(store_a.get(target, &local, remote).as_deref(), Some("id-a"));
        assert_eq!(
            store_b.lease_holder(target, &local, remote).as_deref(),
            Some(store_a.owner())
        );
        store_b.remove(target, &local, remote);
        assert_eq!(store_a.get(target, &local, remote).as_deref(), Some("id-a"));

        assert!(store_a.release_lease(target, &local, remote));
        assert_eq!(store_a.lease_holder(target, &local, remote), None);
        assert!(store_b.put(target, &local, remote, "id-b"));
        assert_eq!(store_b.get(target, &local, remote).as_deref(), Some("id-b"));
        assert_eq!(
            store_b.lease_holder(target, &local, remote).as_deref(),
            Some(store_b.owner())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn id_store_owner_token_survives_release_and_dead_holder_takeover() {
        let dir = unique_dir("store-token");
        let store_dir = dir.join("bulk-transfer-ids");
        let local = dir.join("local.bin");
        let (target, remote) = ("target-token", "/tmp/remote-token.bin");
        let store_a = crate::transfer_cli::TransferIdStore::at(store_dir.clone());
        let token_a = store_a.resolve_owner_token(target, &local, remote);
        assert_eq!(token_a, store_a.owner());
        assert!(store_a.put(target, &local, remote, "id-a"));

        // 活着的 foreign holder 不被抢占: 另一个 store 用自家 owner 作 token, put 拒绝覆盖。
        let store_b = crate::transfer_cli::TransferIdStore::at(store_dir.clone());
        assert_eq!(
            store_b.resolve_owner_token(target, &local, remote),
            store_b.owner()
        );
        assert!(!store_b.put(target, &local, remote, "id-b"));
        assert_eq!(
            store_b.lease_holder(target, &local, remote).as_deref(),
            Some(store_a.owner())
        );
        assert_eq!(store_a.get(target, &local, remote).as_deref(), Some("id-a"));

        // 模拟持有者进程被杀: 侧车仍指向已死 PID, token 保持 token_a。
        let lease_path = std::fs::read_dir(&store_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".lease.json"))
            })
            .expect("lease sidecar");
        let mut lease: Value =
            serde_json::from_slice(&std::fs::read(&lease_path).unwrap()).unwrap();
        lease["owner"] = Value::String("0:dead-holder".to_string());
        std::fs::write(&lease_path, serde_json::to_vec(&lease).unwrap()).unwrap();

        let store_c = crate::transfer_cli::TransferIdStore::at(store_dir.clone());
        assert_eq!(
            store_c.resolve_owner_token(target, &local, remote),
            token_a,
            "死进程残留租约应沿用其逻辑 token 接管"
        );
        assert_eq!(
            store_c.lease_holder(target, &local, remote).as_deref(),
            Some(store_c.owner())
        );
        assert!(store_c.put(target, &local, remote, "id-c"));
        drop(store_c.lease_guard());
        assert_eq!(
            store_c.lease_holder(target, &local, remote),
            None,
            "正常退出释放租约"
        );
        assert_eq!(store_c.get(target, &local, remote).as_deref(), Some("id-c"));

        // 租约释放后条目里仍留着逻辑 token, 下一位可以承接同一逻辑传输身份续传。
        let store_d = crate::transfer_cli::TransferIdStore::at(store_dir);
        assert_eq!(
            store_d.resolve_owner_token(target, &local, remote),
            token_a,
            "正常退出后应从条目沿用既有 token"
        );
        assert_eq!(
            store_d.lease_holder(target, &local, remote).as_deref(),
            Some(store_d.owner())
        );
        drop(store_d.lease_guard());
        drop(store_a.lease_guard());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_same_key_store_claims_have_one_winner_and_one_lease() {
        let dir = unique_dir("store-race");
        let store_dir = dir.join("bulk-transfer-ids");
        let local = dir.join("local.bin");
        let (target, remote) = ("target-race", "/tmp/remote-race.bin");
        let store_a = crate::transfer_cli::TransferIdStore::at(store_dir.clone());
        let store_b = crate::transfer_cli::TransferIdStore::at(store_dir.clone());
        let owner_a = store_a.owner().to_owned();
        let owner_b = store_b.owner().to_owned();
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = mpsc::channel();
        let run = |store: crate::transfer_cli::TransferIdStore, id: &'static str, owner: String| {
            let barrier = Arc::clone(&barrier);
            let local = local.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let won = store.put(target, &local, remote, id);
                tx.send((owner, won, store.lease_holder(target, &local, remote)))
                    .unwrap();
            })
        };
        let thread_a = run(store_a, "id-race-a", owner_a.clone());
        let thread_b = run(store_b, "id-race-b", owner_b.clone());
        thread_a.join().unwrap();
        thread_b.join().unwrap();
        drop(tx);
        let results: Vec<_> = rx.try_iter().collect();
        assert_eq!(results.len(), 2);
        let winners: Vec<_> = results.iter().filter(|(_, won, _)| *won).collect();
        assert_eq!(
            winners.len(),
            1,
            "同键并发 put 只能有一个 owner 胜出: {results:?}"
        );
        let winner = &winners[0].0;
        let reader = crate::transfer_cli::TransferIdStore::at(store_dir);
        assert_eq!(
            reader.lease_holder(target, &local, remote).as_deref(),
            Some(winner.as_str())
        );
        let id = reader.get(target, &local, remote).unwrap();
        assert!(id == "id-race-a" || id == "id-race-b");
        for (owner, won, observed) in results {
            if !won {
                assert_ne!(observed.as_deref(), Some(owner.as_str()));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
