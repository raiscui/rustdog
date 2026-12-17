//! bulk 会话的 owner 租约 (RAI-526)。
//!
//! 一条 `@put-file` / `@get-file` 会话只属于建立它的 iroh 准入 lane (owner = 对端
//! EndpointId + 准入租约 session id)。同键的其他所有者只能等这条会话完成或退出:
//! 续传/分块/提交/读取/取消都要过 owner 校验, 不能凭 transfer_id 把别人的在途会话取消。
//! 通用 TCP/WebSocket/Zenoh 命令没有连接级身份, 传 `None` (旧行为不变)。
//!
//! 租约的生命周期挂在 lane 上: `OwnerLease` drop 时把该所有者仍持有的会话标成无主
//! (保留半成品), 下一条 lane 续传即可接手。

/// 会话所有者身份。相等 = 同一个 iroh 准入 lane。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransferOwner(String);

impl TransferOwner {
    pub(crate) fn new(owner: impl Into<String>) -> Self {
        Self(owner.into())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// iroh lane 的 owner 身份: 对端 endpoint id + 准入租约 session id。
    pub(crate) fn iroh(peer: impl std::fmt::Display, lease: &str) -> Self {
        Self(format!("iroh:{peer}:{lease}"))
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
        execute_file_cancel_for_owner, execute_file_chunk_for_owner, execute_file_end_for_owner,
        execute_file_list, execute_file_read_for_owner, execute_get_file_for_owner,
        execute_put_file_for_owner,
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
}
