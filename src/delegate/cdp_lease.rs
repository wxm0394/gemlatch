use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::runtime_state::{
    make_directory, process_identity, unix_now, validate_task_id, worker_may_be_alive, write_json,
};

const MAX_LEASE_RECORD_BYTES: usize = 64 * 1024;
const UI_DISPATCH_POLL_MS: u64 = 50;

static IN_PROCESS_TARGETS: LazyLock<Mutex<HashSet<(PathBuf, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

type UiDispatchLockMap = HashMap<(PathBuf, u16), Arc<tokio::sync::Mutex<()>>>;

static IN_PROCESS_UI_LOCKS: LazyLock<Mutex<UiDispatchLockMap>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CdpTargetLeaseRecord {
    pub cdp_port: u16,
    pub target_id: String,
    pub task_id: String,
    pub batch_id: Option<String>,
    pub pid: u32,
    pub process_identity: Option<String>,
    pub acquired_unix: u64,
    pub expires_unix: u64,
}

pub fn default_lease_dir(cdp_port: u16) -> PathBuf {
    std::env::temp_dir()
        .join("gemlatch-cdp-leases")
        .join(cdp_port.to_string())
}

fn sha256_hex(input: &str) -> String {
    Sha256::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct InProcessTargetReservation {
    key: Option<(PathBuf, String)>,
}

impl InProcessTargetReservation {
    fn acquire(key: (PathBuf, String)) -> Option<Self> {
        let mut held = IN_PROCESS_TARGETS
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if held.insert(key.clone()) {
            Some(Self { key: Some(key) })
        } else {
            None
        }
    }

    fn take(mut self) -> (PathBuf, String) {
        self.key.take().expect("reservation key already taken")
    }
}

impl Drop for InProcessTargetReservation {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut held = IN_PROCESS_TARGETS
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            held.remove(&key);
        }
    }
}

fn read_existing_record(path: &Path) -> Option<CdpTargetLeaseRecord> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_LEASE_RECORD_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_LEASE_RECORD_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

pub struct CdpTargetLease {
    key: (PathBuf, String),
    lock_file: File,
    meta_path: PathBuf,
    record: CdpTargetLeaseRecord,
}

impl CdpTargetLease {
    pub fn try_acquire(
        cdp_port: u16,
        target_id: &str,
        task_id: &str,
        batch_id: Option<&str>,
        ttl_sec: u64,
    ) -> io::Result<Option<Self>> {
        let dir = default_lease_dir(cdp_port);
        Self::try_acquire_in_dir(&dir, cdp_port, target_id, task_id, batch_id, ttl_sec)
    }

    pub fn try_acquire_in_dir(
        dir: &Path,
        cdp_port: u16,
        target_id: &str,
        task_id: &str,
        batch_id: Option<&str>,
        ttl_sec: u64,
    ) -> io::Result<Option<Self>> {
        if target_id.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "CDP target_id must not be empty",
            ));
        }
        validate_task_id(task_id)?;

        let canonical_dir = make_directory(dir)?;
        let Some(reservation) =
            InProcessTargetReservation::acquire((canonical_dir.clone(), target_id.to_owned()))
        else {
            return Ok(None);
        };

        let digest = sha256_hex(target_id);
        let lock_path = canonical_dir.join(format!("{digest}.lock"));
        let meta_path = canonical_dir.join(format!("{digest}.json"));

        if let Ok(meta) = fs::symlink_metadata(&lock_path)
            && !meta.file_type().is_file()
        {
            return Err(io::Error::other(
                "CDP lease lock path must be a regular file",
            ));
        }
        if let Ok(meta) = fs::symlink_metadata(&meta_path)
            && !meta.file_type().is_file()
        {
            return Err(io::Error::other(
                "CDP lease metadata path must be a regular file",
            ));
        }

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;

        match lock_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(err)) => return Err(err),
        }

        let now = unix_now();
        let pid = std::process::id();
        if let Some(existing) = read_existing_record(&meta_path)
            && existing.pid != pid
            && existing.expires_unix > now
            && worker_may_be_alive(existing.pid, existing.process_identity.as_deref())
        {
            let _ = lock_file.unlock();
            return Ok(None);
        }

        let record = CdpTargetLeaseRecord {
            cdp_port,
            target_id: target_id.to_owned(),
            task_id: task_id.to_owned(),
            batch_id: batch_id.map(str::to_owned),
            pid,
            process_identity: process_identity(pid),
            acquired_unix: now,
            expires_unix: now.saturating_add(ttl_sec.max(1)),
        };
        if let Err(err) = write_json(&meta_path, &record) {
            let _ = lock_file.unlock();
            return Err(err);
        }

        Ok(Some(Self {
            key: reservation.take(),
            lock_file,
            meta_path,
            record,
        }))
    }

    pub fn target_id(&self) -> &str {
        &self.record.target_id
    }

    pub fn record(&self) -> &CdpTargetLeaseRecord {
        &self.record
    }
}

impl Drop for CdpTargetLease {
    fn drop(&mut self) {
        match fs::remove_file(&self.meta_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
        let _ = self.lock_file.unlock();
        let mut held = IN_PROCESS_TARGETS
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        held.remove(&self.key);
    }
}

fn dispatch_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub struct CdpUiDispatchGuard {
    lock_file: File,
    _in_process_guard: tokio::sync::OwnedMutexGuard<()>,
}

impl CdpUiDispatchGuard {
    /// Keep the cooldown across CLI exits. The next holder waits under the same
    /// OS lock while the sender immediately starts monitoring its own tab.
    pub async fn release_after_send(mut self, stagger_ms: u64) {
        if stagger_ms == 0 {
            return;
        }
        let next = dispatch_clock_ms().saturating_add(stagger_ms);
        let saved = self
            .lock_file
            .rewind()
            .and_then(|_| self.lock_file.write_all(&next.to_le_bytes()));
        if saved.is_err() {
            tokio::time::sleep(Duration::from_millis(stagger_ms)).await;
        }
    }

    pub async fn acquire(cdp_port: u16, timeout: Duration) -> io::Result<Self> {
        let dir = default_lease_dir(cdp_port);
        Self::acquire_in_dir(&dir, cdp_port, timeout).await
    }

    pub async fn acquire_in_dir(dir: &Path, cdp_port: u16, timeout: Duration) -> io::Result<Self> {
        let canonical_dir = make_directory(dir)?;
        let deadline = tokio::time::Instant::now() + timeout;

        let mutex = {
            let mut map = IN_PROCESS_UI_LOCKS
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            map.entry((canonical_dir.clone(), cdp_port))
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let in_process_guard = tokio::time::timeout(remaining, mutex.lock_owned())
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for in-process CDP UI dispatch lock",
                )
            })?;

        let lock_path = canonical_dir.join(format!("ui-dispatch-{cdp_port}.lock"));
        if let Ok(meta) = fs::symlink_metadata(&lock_path)
            && !meta.file_type().is_file()
        {
            return Err(io::Error::other(
                "CDP UI dispatch lock path must be a regular file",
            ));
        }

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;

        loop {
            match lock_file.try_lock() {
                Ok(()) => {
                    let mut guard = Self {
                        lock_file,
                        _in_process_guard: in_process_guard,
                    };
                    if guard.lock_file.metadata()?.len() != 0 {
                        let mut bytes = [0; 8];
                        guard.lock_file.read_exact(&mut bytes)?;
                        let delay = u64::from_le_bytes(bytes).saturating_sub(dispatch_clock_ms());
                        if delay > 0 {
                            tokio::time::timeout_at(
                                deadline,
                                tokio::time::sleep(Duration::from_millis(delay)),
                            )
                            .await
                            .map_err(|_| {
                                io::Error::new(io::ErrorKind::TimedOut, "CDP UI dispatch cooldown")
                            })?;
                        }
                    }
                    return Ok(guard);
                }
                Err(TryLockError::WouldBlock) => {
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out waiting for OS CDP UI dispatch lock",
                        ));
                    }
                    let sleep_for = Duration::from_millis(UI_DISPATCH_POLL_MS)
                        .min(deadline.saturating_duration_since(now));
                    tokio::time::sleep(sleep_for).await;
                }
                Err(TryLockError::Error(err)) => return Err(err),
            }
        }
    }
}

impl Drop for CdpUiDispatchGuard {
    fn drop(&mut self) {
        let _ = self.lock_file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tempfile::tempdir;

    use super::*;

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_sleeping_child() -> ChildGuard {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("ping");
            c.args(["-n", "15", "127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new("sleep");
            c.arg("15");
            c
        };
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleeping child process");
        ChildGuard(child)
    }

    #[test]
    fn in_process_target_lease_excludes_concurrent_acquire_and_releases_on_drop() {
        let dir = tempdir().unwrap();
        let first = CdpTargetLease::try_acquire_in_dir(
            dir.path(),
            9222,
            "TARGET_ABC",
            "t_1111",
            Some("batch_1"),
            60,
        )
        .unwrap()
        .expect("first lease must succeed");
        assert_eq!(first.target_id(), "TARGET_ABC");
        assert_eq!(first.record().task_id, "t_1111");
        assert_eq!(first.record().batch_id.as_deref(), Some("batch_1"));
        assert_eq!(first.record().cdp_port, 9222);

        let second =
            CdpTargetLease::try_acquire_in_dir(dir.path(), 9222, "TARGET_ABC", "t_2222", None, 60)
                .unwrap();
        assert!(second.is_none(), "second acquire must fail closed");

        // Different target in same directory succeeds independently.
        let other =
            CdpTargetLease::try_acquire_in_dir(dir.path(), 9222, "TARGET_XYZ", "t_2222", None, 60)
                .unwrap();
        assert!(other.is_some());

        drop(first);

        let reacquired =
            CdpTargetLease::try_acquire_in_dir(dir.path(), 9222, "TARGET_ABC", "t_3333", None, 60)
                .unwrap()
                .expect("reacquire after drop must succeed");
        assert_eq!(reacquired.record().task_id, "t_3333");

        // Invalid inputs are rejected.
        assert!(
            CdpTargetLease::try_acquire_in_dir(dir.path(), 9222, "   ", "t_4444", None, 60)
                .is_err()
        );
        assert!(
            CdpTargetLease::try_acquire_in_dir(dir.path(), 9222, "TARGET_Z", "../bad", None, 60)
                .is_err()
        );
    }

    #[test]
    fn live_foreign_pid_fails_closed_while_dead_pid_and_expired_lease_are_reclaimed() {
        let dir = tempdir().unwrap();
        let canonical = make_directory(dir.path()).unwrap();
        let target_id = "TARGET_RECOVERY";
        let meta_path = canonical.join(format!("{}.json", sha256_hex(target_id)));

        // Live foreign PID + unexpired TTL => must fail closed (Ok(None)).
        let mut child = spawn_sleeping_child();
        let foreign_pid = child.0.id();
        let foreign_identity = process_identity(foreign_pid);
        let live_record = CdpTargetLeaseRecord {
            cdp_port: 9222,
            target_id: target_id.into(),
            task_id: "t_aaaa".into(),
            batch_id: None,
            pid: foreign_pid,
            process_identity: foreign_identity.clone(),
            acquired_unix: unix_now(),
            expires_unix: unix_now().saturating_add(300),
        };
        write_json(&meta_path, &live_record).unwrap();

        let blocked =
            CdpTargetLease::try_acquire_in_dir(dir.path(), 9222, target_id, "t_bbbb", None, 60)
                .unwrap();
        assert!(
            blocked.is_none(),
            "live foreign PID metadata must fail closed"
        );

        // Live foreign PID + expired timestamp => safely reclaimed.
        let expired_record = CdpTargetLeaseRecord {
            expires_unix: unix_now().saturating_sub(10),
            ..live_record.clone()
        };
        write_json(&meta_path, &expired_record).unwrap();

        let reclaimed_expired =
            CdpTargetLease::try_acquire_in_dir(dir.path(), 9222, target_id, "t_cccc", None, 60)
                .unwrap()
                .expect("expired foreign lease must be reclaimed");
        assert_eq!(reclaimed_expired.record().pid, std::process::id());
        drop(reclaimed_expired);

        // Kill child so foreign_pid is now dead, write unexpired metadata => safely reclaimed.
        let _ = child.0.kill();
        let _ = child.0.wait();
        let dead_record = CdpTargetLeaseRecord {
            cdp_port: 9222,
            target_id: target_id.into(),
            task_id: "t_dddd".into(),
            batch_id: None,
            pid: foreign_pid,
            process_identity: foreign_identity,
            acquired_unix: unix_now(),
            expires_unix: unix_now().saturating_add(300),
        };
        write_json(&meta_path, &dead_record).unwrap();

        let reclaimed_dead =
            CdpTargetLease::try_acquire_in_dir(dir.path(), 9222, target_id, "t_eeee", None, 60)
                .unwrap()
                .expect("dead PID metadata must be reclaimed");
        assert_eq!(reclaimed_dead.record().task_id, "t_eeee");
    }

    #[tokio::test]
    async fn next_holder_observes_dispatch_cooldown_after_release() {
        let dir = tempdir().unwrap();
        let acquire = |timeout| CdpUiDispatchGuard::acquire_in_dir(dir.path(), 9222, timeout);
        let first = acquire(Duration::from_secs(1)).await.unwrap();
        first.release_after_send(250).await;
        let Err(err) = acquire(Duration::from_millis(10)).await else {
            panic!("next dispatch started during the cooldown");
        };
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        acquire(Duration::from_secs(2)).await.unwrap();
    }

    #[tokio::test]
    async fn ui_dispatch_guard_strictly_serializes_concurrent_tasks() {
        let dir = tempdir().unwrap();
        let dir_path = dir.path().to_path_buf();
        let active = Arc::new(AtomicUsize::new(0));
        let overlaps = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let p = dir_path.clone();
            let active = active.clone();
            let overlaps = overlaps.clone();
            handles.push(tokio::spawn(async move {
                let _guard = CdpUiDispatchGuard::acquire_in_dir(&p, 9222, Duration::from_secs(5))
                    .await
                    .expect("acquire UI dispatch guard");
                let prev = active.fetch_add(1, Ordering::SeqCst);
                if prev > 0 {
                    overlaps.fetch_add(1, Ordering::SeqCst);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }

        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(overlaps.load(Ordering::SeqCst), 0);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }
}
