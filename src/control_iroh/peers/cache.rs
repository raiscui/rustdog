use super::{DirectoryPeers, Peer};
use crate::control_iroh::{
    certificates, directory_url_ok, DirectoryDial, DirectoryEntry, EndpointId, RelayUrl, Result,
    LEASE, MAX_DIRECTORY_LIST,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;

const CACHE_DIR: &str = "iroh-peers";
const LEASE_MS: u64 = LEASE.as_millis() as u64;
const MAX_SNAPSHOT: usize = MAX_DIRECTORY_LIST + 1024;
const LOCK_BUDGET: Duration = Duration::from_millis(250);
const LOCK_RETRY: Duration = Duration::from_millis(5);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Snapshot<T> {
    scope: String,
    observed_at_unix_ms: u64,
    entries: T,
}

pub(super) struct Writer {
    dir: PathBuf,
    reader_directory: String,
    scope: Result<String>,
    observed_at_unix_ms: u64,
}

impl Writer {
    pub(super) fn open(reader: EndpointId, dial: &DirectoryDial, routable: bool) -> Result<Self> {
        let dir = cache_dir(true)?;
        let reader_directory = reader_directory(reader, dial.addr.id);
        let scope = scope(&reader_directory, dial, routable);
        Ok(Self {
            dir,
            reader_directory,
            scope,
            observed_at_unix_ms: unix_ms()?,
        })
    }

    pub(super) fn replace(
        self,
        dial: &DirectoryDial,
        routable: bool,
        entries: &[DirectoryEntry],
    ) -> Result<()> {
        let expected_scope = self.scope.as_ref().map_err(|err| err.to_string())?;
        if scope(&self.reader_directory, dial, routable)? != *expected_scope {
            return Err("iroh directory trust changed during list".into());
        }
        let path = snapshot_path(&self.dir, expected_scope);
        let snapshot = Snapshot {
            scope: expected_scope.clone(),
            observed_at_unix_ms: self.observed_at_unix_ms,
            entries,
        };
        let file = entries_valid(entries)
            .then(|| stage(&self.dir, &snapshot))
            .transpose()?;
        let _lock = self.update_lock()?;
        if refused_since(
            &self.dir,
            &self.reader_directory,
            snapshot.observed_at_unix_ms,
        )? {
            return Ok(());
        }
        let now = unix_ms()?;
        if load_snapshot(&path, expected_scope).is_ok_and(|current| {
            (snapshot.observed_at_unix_ms..=now).contains(&current.observed_at_unix_ms)
        }) {
            return Ok(());
        }
        let Some(file) = file else {
            remove_if_exists(path)?;
            return Err("iroh directory list is not cacheable".into());
        };
        file.persist(&path)?;
        match refused_since(
            &self.dir,
            &self.reader_directory,
            snapshot.observed_at_unix_ms,
        ) {
            Ok(false) => {}
            result => {
                remove_if_exists(path)?;
                result?;
            }
        }
        Ok(())
    }

    pub(super) fn invalidate(self) -> Result<()> {
        self.invalidate_at(unix_ms()?)
    }

    fn invalidate_at(self, refused_at: u64) -> Result<()> {
        let Ok(_lock) = self.update_lock() else {
            return self.record_fallback(refused_at);
        };
        let record =
            self.record_refusal(refusal_path(&self.dir, &self.reader_directory), refused_at);
        let purged = self.purge_snapshots(refused_at);
        record.or_else(|_| self.record_fallback(refused_at))?;
        purged
    }

    fn record_fallback(&self, refused_at: u64) -> Result<()> {
        let _guard = lock_file(
            &self
                .dir
                .join(format!("{}.refusal-lock", self.reader_directory)),
        )?;
        self.record_refusal(
            fallback_refusal_path(&self.dir, &self.reader_directory),
            refused_at,
        )
    }

    fn record_refusal(&self, path: PathBuf, refused_at: u64) -> Result<()> {
        if !marker_refuses(&path, refused_at)? {
            stage(&self.dir, &refused_at)?.persist(path)?;
        }
        Ok(())
    }

    fn purge_snapshots(&self, refused_at: u64) -> Result<()> {
        let prefix = format!("{}-", self.reader_directory);
        let mut result = Ok(());
        for entry in fs::read_dir(&self.dir)? {
            let purged = entry.and_then(|entry| {
                let path = entry.path();
                let Some(scope) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix(".json"))
                    .filter(|name| name.starts_with(&prefix))
                else {
                    return Ok(());
                };
                if !load_snapshot(&path, scope).is_ok_and(|s| s.observed_at_unix_ms > refused_at) {
                    remove_if_exists(path)?;
                }
                Ok(())
            });
            if let Err(err) = purged {
                result = Err(err.into());
            }
        }
        result
    }

    fn update_lock(&self) -> Result<File> {
        let path = self.dir.join(format!("{}.lock", self.reader_directory));
        if path.is_dir() {
            return lock_file(&path.with_extension("alternate-lock"));
        }
        lock_file(&path)
    }
}

fn lock_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let deadline = Instant::now() + LOCK_BUDGET;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => thread::sleep(LOCK_RETRY),
            Err(err) => return Err(err.into()),
        }
    }
}

pub(super) fn read(
    reader: EndpointId,
    dial: &DirectoryDial,
    routable: bool,
) -> Result<DirectoryPeers> {
    let dir = cache_dir(false).map_err(read_error)?;
    let reader_directory = reader_directory(reader, dial.addr.id);
    let scope = scope(&reader_directory, dial, routable)
        .map_err(|err| format!("iroh_peers_cache_unavailable: {err}"))?;
    let path = snapshot_path(&dir, &scope);
    let mut snapshot = load_snapshot(&path, &scope)?;
    if refused_since(&dir, &reader_directory, snapshot.observed_at_unix_ms)? {
        return Err("iroh_peers_cache_missing".into());
    }
    let elapsed = unix_ms()?
        .checked_sub(snapshot.observed_at_unix_ms)
        .ok_or("iroh_peers_cache_future")?
        .saturating_add(1);
    if elapsed >= LEASE_MS {
        return Err("iroh_peers_cache_expired".into());
    }
    let was_empty = snapshot.entries.is_empty();
    snapshot.entries.retain_mut(|entry| {
        entry.lease_remaining_ms = entry.lease_remaining_ms.saturating_sub(elapsed);
        entry.lease_remaining_ms != 0
    });
    if !was_empty && snapshot.entries.is_empty() {
        return Err("iroh_peers_cache_expired".into());
    }
    Ok(DirectoryPeers {
        peers: snapshot
            .entries
            .into_iter()
            .map(|entry| Peer { entry, probe: None })
            .collect(),
        observed_at_unix_ms: Some(snapshot.observed_at_unix_ms),
        list_received_at_unix_ms: None,
    })
}

fn load_snapshot(path: &Path, scope: &str) -> Result<Snapshot<Vec<DirectoryEntry>>> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take((MAX_SNAPSHOT + 1) as u64).read_to_end(&mut bytes))
        .map_err(read_error)?;
    if bytes.len() > MAX_SNAPSHOT {
        return Err("iroh_peers_cache_corrupt: snapshot exceeds size limit".into());
    }
    let snapshot: Snapshot<Vec<DirectoryEntry>> =
        serde_json::from_slice(&bytes).map_err(|err| format!("iroh_peers_cache_corrupt: {err}"))?;
    if snapshot.scope != scope || !entries_valid(&snapshot.entries) {
        return Err("iroh_peers_cache_corrupt: wrong scope or invalid entries".into());
    }
    Ok(snapshot)
}

fn cache_dir(create: bool) -> io::Result<PathBuf> {
    let dir = crate::config::resolve_user_config_dir()
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| io::Error::other("no user config directory"))?
        .join(CACHE_DIR);
    if create {
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
    }
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() {
        return Err(io::Error::other("invalid peers cache directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other("peers cache directory is not private"));
        }
    }
    Ok(dir)
}

fn reader_directory(reader: EndpointId, directory: EndpointId) -> String {
    let mut digest = Sha256::new();
    digest.update(reader.as_bytes());
    digest.update(directory.as_bytes());
    format!("{:x}", digest.finalize())
}

fn scope(reader_directory: &str, dial: &DirectoryDial, routable: bool) -> Result<String> {
    let mut digest = Sha256::new();
    digest.update([u8::from(routable)]);
    if let Some(relay) = &dial.relay {
        directory_url_ok(&relay.url, routable)?;
        if !public_relay_url(&relay.url) {
            return Err("iroh directory relay URL is not cacheable".into());
        }
        let mut anchors: Vec<_> = certificates(&relay.root_cert)?
            .iter()
            .map(|cert| Sha256::digest(cert.as_ref()))
            .collect();
        anchors.sort_unstable();
        anchors.dedup();
        if anchors.is_empty() {
            return Err("iroh directory relay has no trust anchors".into());
        }
        digest.update(b"relay");
        digest.update((anchors.len() as u64).to_le_bytes());
        for anchor in anchors {
            digest.update(anchor);
        }
        digest.update(relay.url.as_str());
    } else {
        let addr = dial
            .addr
            .ip_addrs()
            .next()
            .ok_or("missing directory address")?;
        digest.update(b"direct");
        digest.update(addr.to_string());
    }
    Ok(format!("{reader_directory}-{:x}", digest.finalize()))
}

fn public_relay_url(url: &RelayUrl) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
}

fn entries_valid(entries: &[DirectoryEntry]) -> bool {
    entries
        .iter()
        .all(|entry| entry.lease_remaining_ms <= LEASE_MS && public_relay_url(&entry.relay))
}

fn snapshot_path(dir: &Path, scope: &str) -> PathBuf {
    dir.join(format!("{scope}.json"))
}

fn refusal_path(dir: &Path, reader_directory: &str) -> PathBuf {
    dir.join(format!("{reader_directory}.refused"))
}

fn fallback_refusal_path(dir: &Path, reader_directory: &str) -> PathBuf {
    dir.join(format!("{reader_directory}.refused-fallback"))
}

fn refused_since(dir: &Path, reader_directory: &str, observed_at: u64) -> Result<bool> {
    Ok(
        marker_refuses(&fallback_refusal_path(dir, reader_directory), observed_at)?
            || marker_refuses(&refusal_path(dir, reader_directory), observed_at)?,
    )
}

fn marker_refuses(path: &Path, observed_at: u64) -> Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(read_error(err).into()),
    };
    let mut bytes = Vec::new();
    file.take(33).read_to_end(&mut bytes).map_err(read_error)?;
    if bytes.len() > 32 {
        return Err("iroh_peers_cache_corrupt: invalid refusal marker".into());
    }
    let cutoff: u64 =
        serde_json::from_slice(&bytes).map_err(|err| format!("iroh_peers_cache_corrupt: {err}"))?;
    Ok(cutoff >= observed_at)
}

fn stage<T: Serialize>(dir: &Path, value: &T) -> Result<NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix(".snapshot-")
        .tempfile_in(dir)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.as_file().sync_all()?;
    Ok(file)
}

fn remove_if_exists(path: PathBuf) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn read_error(err: io::Error) -> String {
    if err.kind() == io::ErrorKind::NotFound {
        "iroh_peers_cache_missing".to_owned()
    } else {
        format!("iroh_peers_cache_unavailable: {err}")
    }
}

fn unix_ms() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_iroh::{EndpointAddr, SecretKey};

    #[test]
    fn late_list_cannot_overwrite_newer_or_revive_refused_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let reader = SecretKey::from_bytes(&[1; 32]).public();
        let directory = SecretKey::from_bytes(&[2; 32]).public();
        let dial = DirectoryDial {
            addr: EndpointAddr::new(directory).with_ip_addr("127.0.0.1:1234".parse()?),
            relay: None,
        };
        let id = reader_directory(reader, directory);
        let store = |observed_at_unix_ms| Writer {
            dir: dir.path().to_owned(),
            reader_directory: id.clone(),
            scope: scope(&id, &dial, false),
            observed_at_unix_ms,
        };
        let newer = unix_ms()?;
        let earlier = newer - 1;
        let scope = scope(&id, &dial, false)?;
        let path = snapshot_path(dir.path(), &scope);
        store(newer).replace(&dial, false, &[])?;
        store(earlier).replace(&dial, false, &[])?;
        assert_eq!(load_snapshot(&path, &scope)?.observed_at_unix_ms, newer);

        store(newer).invalidate()?;
        store(earlier).replace(&dial, false, &[])?;
        assert!(
            !path.exists(),
            "a List started before refusal repopulated the cache"
        );
        Ok(())
    }

    #[test]
    fn refusal_during_an_update_blocks_older_lists_without_unlocked_deletion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let directory = SecretKey::from_bytes(&[2; 32]).public();
        let dial = DirectoryDial {
            addr: EndpointAddr::new(directory).with_ip_addr("127.0.0.1:1234".parse()?),
            relay: None,
        };
        let id = reader_directory(SecretKey::from_bytes(&[1; 32]).public(), directory);
        let store = |observed_at_unix_ms| Writer {
            dir: dir.path().to_owned(),
            reader_directory: id.clone(),
            scope: scope(&id, &dial, false),
            observed_at_unix_ms,
        };
        let fresh = unix_ms()?;
        let cutoff = fresh - 1;
        let old = cutoff - 1;
        let scope = scope(&id, &dial, false)?;
        let path = snapshot_path(dir.path(), &scope);
        store(old).replace(&dial, false, &[])?;
        let lock = store(old).update_lock()?;
        store(old).invalidate_at(cutoff)?;
        assert_eq!(load_snapshot(&path, &scope)?.observed_at_unix_ms, old);
        drop(lock);
        File::options()
            .write(true)
            .open(fallback_refusal_path(dir.path(), &id))?
            .set_modified(UNIX_EPOCH)?;
        assert!(refused_since(dir.path(), &id, old)?);
        store(fresh).replace(&dial, false, &[])?;
        store(old).invalidate_at(cutoff)?;
        store(old).replace(&dial, false, &[])?;
        assert!(!refused_since(dir.path(), &id, fresh)?);
        assert_eq!(load_snapshot(&path, &scope)?.observed_at_unix_ms, fresh);
        Ok(())
    }

    #[test]
    fn refused_list_purges_and_blocks_late_list_when_lock_or_marker_fails() -> Result<()> {
        for fail_lock in [true, false] {
            let dir = tempfile::tempdir()?;
            let directory = SecretKey::from_bytes(&[2; 32]).public();
            let dial = DirectoryDial {
                addr: EndpointAddr::new(directory).with_ip_addr("127.0.0.1:1234".parse()?),
                relay: None,
            };
            let id = reader_directory(SecretKey::from_bytes(&[1; 32]).public(), directory);
            let earlier = unix_ms()? - 1;
            let store = || Writer {
                dir: dir.path().to_owned(),
                reader_directory: id.clone(),
                scope: scope(&id, &dial, false),
                observed_at_unix_ms: earlier,
            };
            let path = snapshot_path(dir.path(), &scope(&id, &dial, false)?);
            store().replace(&dial, false, &[])?;
            let obstruction = if fail_lock {
                let lock = dir.path().join(format!("{id}.lock"));
                fs::remove_file(&lock)?;
                lock
            } else {
                refusal_path(dir.path(), &id)
            };
            fs::create_dir(&obstruction)?;

            let _ = store().invalidate();
            assert!(!path.exists(), "denial must purge despite {obstruction:?}");
            fs::remove_dir(obstruction)?;
            store().replace(&dial, false, &[])?;
            assert!(
                !path.exists(),
                "late List must not resurrect a denied cache"
            );
        }
        Ok(())
    }
}
