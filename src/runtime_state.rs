use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::clock::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tempfile::NamedTempFile;

use crate::delegate::DelegateReport;

const LEASE: &str = "isolation_lease.json";
const COOLDOWNS: &str = "model_cooldowns.json";
pub const DEFAULT_RETRY_AFTER_SEC: u64 = 600;
pub const BATCH_CHECKPOINT_SCHEMA_VERSION: u32 = 2;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ManagedTaskRequest {
    pub isolate: bool,
    pub base_ref: Option<String>,
    pub export_patch_only: bool,
    pub share_cargo_target: bool,
    pub timeout_sec: u64,
    pub worker_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
}

impl Default for ManagedTaskRequest {
    fn default() -> Self {
        Self {
            isolate: false,
            base_ref: None,
            export_patch_only: false,
            share_cargo_target: false,
            timeout_sec: 600,
            worker_pid: None,
            branch_name: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Isolation {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub base: String,
    pub export_patch_only: bool,
    pub cargo_target_dir: Option<PathBuf>,
    #[serde(default)]
    pub private_cargo_target: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Lease {
    pub task_id: String,
    pub original_root: PathBuf,
    pub active_root: PathBuf,
    pub worker_pid: Option<u32>,
    #[serde(with = "datetime")]
    pub expires_at: DateTime<Utc>,
    #[serde(flatten)]
    pub isolation: Option<Isolation>,
}

impl Lease {
    pub fn orphaned(&self) -> bool {
        match self.worker_pid {
            Some(pid) => !process_alive(pid),
            None => self.expires_at <= Utc::now(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct IsolationResult {
    pub isolation_branch: String,
    pub commit_sha: Option<String>,
    pub diff_stat: String,
    pub merge_command: Option<String>,
    pub patch_path: Option<PathBuf>,
    #[serde(default)]
    pub recovery_path: Option<PathBuf>,
    #[serde(default)]
    pub recovery_sha256: Option<String>,
    #[serde(default)]
    pub delivery_tree: Option<String>,
    #[serde(default)]
    pub delivery_patch_path: Option<PathBuf>,
    #[serde(default)]
    pub artifact_status: Option<String>,
    #[serde(default)]
    pub patch_applicable: bool,
    #[serde(default)]
    pub retained_worktree: Option<PathBuf>,
    #[serde(default)]
    pub preservation_error: Option<String>,
}

/// Separate versioned record keeps historical leases readable.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerHealth {
    pub task_id: String,
    pub process_identity: Option<String>,
    pub heartbeat_unix: u64,
    pub progress_seq: u64,
    pub completed_calls: u64,
    pub progress_unix: u64,
    pub phase: String,
    pub phase_started_unix: u64,
    pub cancellation_unix: Option<u64>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RecoveryDiagnostic {
    pub task_id: Option<String>,
    pub status: String,
    pub reason: String,
    pub attempts: u32,
    pub next_retry_unix: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BatchCheckpointItem {
    pub id: String,
    pub index: usize,
    pub task_id: Option<String>,
    pub status: String,
    pub send_phase: String,
    pub exit_code: Option<i32>,
    pub exit_reason: Option<String>,
    pub target_id: Option<String>,
    pub isolation_branch: Option<String>,
    pub commit_sha: Option<String>,
    pub worktree_path: Option<PathBuf>,
    pub retained_worktree: Option<PathBuf>,
    pub artifact_status: Option<String>,
    pub report_path: Option<String>,
    pub worker_pid: Option<u32>,
    pub process_identity: Option<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
    pub retry_after_sec: Option<u64>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "crate::metrics::TaskMetrics::is_zero")]
    pub metrics: crate::metrics::TaskMetrics,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchCheckpoint {
    pub schema_version: u32,
    pub batch_id: String,
    pub status: String,
    pub max_parallel: usize,
    pub base_head: Option<String>,
    pub workspace_root: Option<PathBuf>,
    pub scheduler_pid: Option<u32>,
    pub scheduler_identity: Option<String>,
    pub scheduler_id: Option<String>,
    /// Advances on full scheduler saves. Gateway item updates merge into that revision.
    pub revision: u64,
    pub manifest_hash: String,
    pub manifest_json: Option<serde_json::Value>,
    /// Set on disk and in progress responses. Full reads hydrate the manifest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manifest_external: bool,
    pub created_at: String,
    pub updated_at: String,
    pub paused_reason: Option<String>,
    pub cooldown_until_unix: Option<u64>,
    pub retry_after_sec: Option<u64>,
    pub report_path: Option<String>,
    pub resume_history: Vec<String>,
    pub items: Vec<BatchCheckpointItem>,
}

impl BatchCheckpoint {
    pub fn saved_manifest_hash(&self) -> String {
        self.manifest_json
            .as_ref()
            .map(|manifest| crate::read_output::sha256_hex(manifest.to_string().as_bytes()))
            .unwrap_or_default()
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchSummary {
    batch_id: String,
    status: String,
    max_parallel: usize,
    updated_at: String,
    paused_reason: Option<String>,
    cooldown_until_unix: Option<u64>,
    total: usize,
    by_status: BTreeMap<String, usize>,
    report_path: Option<String>,
}

impl From<BatchCheckpoint> for BatchSummary {
    fn from(cp: BatchCheckpoint) -> Self {
        let mut by_status = BTreeMap::new();
        for item in &cp.items {
            *by_status.entry(item.status.clone()).or_default() += 1;
        }
        Self {
            batch_id: cp.batch_id,
            status: cp.status,
            max_parallel: cp.max_parallel,
            updated_at: cp.updated_at,
            paused_reason: cp.paused_reason,
            cooldown_until_unix: cp.cooldown_until_unix,
            total: cp.items.len(),
            by_status,
            report_path: cp.report_path,
        }
    }
}

struct CachedSummary {
    modified: std::time::SystemTime,
    size: u64,
    summary: BatchSummary,
}

pub struct RuntimeState {
    dir: PathBuf,
    reports: PathBuf,
    hooks: PathBuf,
    leases: PathBuf,
    health: PathBuf,
    recovery: PathBuf,
    batches: PathBuf,
    batch_summaries: Mutex<BTreeMap<PathBuf, CachedSummary>>,
    /// Serialize progress read/modify/write without waiting for unrelated Git operations.
    pub batch_update: tokio::sync::Mutex<()>,
    batch_changed: tokio::sync::watch::Sender<u64>,
    cooldown_lock: Mutex<()>,
}

impl RuntimeState {
    pub fn open(parent: &Path, port: u16) -> io::Result<Self> {
        let root = make_directory(&parent.join(".runtime"))?;
        let dir = make_directory(&root.join(port.to_string()))?;
        let reports = make_directory(&dir.join("reports"))?;
        let hooks = make_directory(&dir.join("empty-hooks"))?;
        if hooks.read_dir()?.next().is_some() {
            return Err(io::Error::other(
                "runtime empty-hooks directory must be empty",
            ));
        }
        let leases = make_directory(&dir.join("leases"))?;
        let health = make_directory(&dir.join("health"))?;
        let recovery = make_directory(&dir.join("recovery"))?;
        let batches = make_directory(&dir.join("batches"))?;
        Ok(Self {
            dir,
            reports,
            hooks,
            leases,
            health,
            recovery,
            batches,
            batch_summaries: Mutex::new(BTreeMap::new()),
            batch_update: tokio::sync::Mutex::new(()),
            batch_changed: tokio::sync::watch::channel(0).0,
            cooldown_lock: Mutex::new(()),
        })
    }

    /// Retain all recovery artifacts until explicit operator cleanup. Refuse new
    /// managed tasks at the budget instead of evicting possibly referenced data.
    pub fn ensure_report_capacity(&self) -> io::Result<()> {
        let mut count = 0usize;
        let mut bytes = 0u64;
        let mut directories = vec![self.reports.clone()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                count += 1;
                // On Windows directory enumeration already supplies the file size and kind.
                let metadata = entry.metadata()?;
                if metadata.is_dir() && !metadata.file_type().is_symlink() {
                    directories.push(entry.path());
                } else if metadata.is_file() {
                    bytes = bytes.saturating_add(metadata.len());
                }
                if count >= 4096 || bytes >= 1024 * 1024 * 1024 {
                    return Err(io::Error::other(
                        "resource_limit: report storage reached 4096 entries or 1 GiB; archive unreferenced completed reports before submitting another managed task",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn worker_health(&self) -> io::Result<Option<WorkerHealth>> {
        read_json(&self.dir.join("worker_health.json"), 64 * 1024)
    }
    pub fn set_worker_health(&self, value: &WorkerHealth) -> io::Result<()> {
        write_json(&self.dir.join("worker_health.json"), value)
    }
    pub fn recovery_diagnostic(&self) -> io::Result<Option<RecoveryDiagnostic>> {
        read_json(&self.dir.join("recovery.json"), 64 * 1024)
    }
    pub fn record_recovery(
        &self,
        task_id: Option<&str>,
        status: &str,
        reason: &str,
    ) -> io::Result<()> {
        let previous = self
            .recovery_diagnostic()?
            .filter(|d| d.task_id.as_deref() == task_id);
        let attempts = previous.map_or(1, |d| d.attempts.saturating_add(1));
        let retry = (2u64.saturating_pow(attempts.min(8))).min(300);
        write_json(
            &self.dir.join("recovery.json"),
            &RecoveryDiagnostic {
                task_id: task_id.map(str::to_owned),
                status: status.to_owned(),
                reason: crate::guard::truncate_utf8(reason, 4096, "..."),
                attempts,
                next_retry_unix: unix_now().saturating_add(retry),
            },
        )
    }
    pub fn clear_recovery(&self) -> io::Result<()> {
        for name in ["worker_health.json", "recovery.json"] {
            match fs::remove_file(self.dir.join(name)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn tasks_path(&self) -> PathBuf {
        self.dir.join("tasks.json")
    }

    pub fn hooks(&self) -> &Path {
        &self.hooks
    }

    pub fn reports(&self) -> &Path {
        &self.reports
    }

    pub fn legacy_lease(&self) -> io::Result<Option<Lease>> {
        let lease: Option<Lease> = read_json(&self.dir.join(LEASE), 64 * 1024)?;
        if let Some(lease) = &lease {
            validate_lease(lease)?;
        }
        Ok(lease)
    }

    pub fn lease(&self) -> io::Result<Option<Lease>> {
        self.legacy_lease()
    }

    pub fn set_lease(&self, lease: &Lease) -> io::Result<()> {
        write_json(&self.dir.join(LEASE), lease)
    }

    pub fn clear_lease(&self) -> io::Result<()> {
        self.clear_recovery()?;
        fs::remove_file(self.dir.join(LEASE))
    }

    pub fn lease_for(&self, id: &str) -> io::Result<Option<Lease>> {
        validate_task_id(id)?;
        if let Some(lease) = read_json::<Lease>(&self.leases.join(format!("{id}.json")), 64 * 1024)?
        {
            if lease.task_id != id {
                return Err(io::Error::other("lease task_id mismatch"));
            }
            validate_lease(&lease)?;
            return Ok(Some(lease));
        }
        Ok(self.legacy_lease()?.filter(|lease| lease.task_id == id))
    }

    pub fn set_lease_for(&self, lease: &Lease) -> io::Result<()> {
        validate_lease(lease)?;
        write_json(&self.leases.join(format!("{}.json", lease.task_id)), lease)
    }

    pub fn clear_lease_for(&self, id: &str) -> io::Result<()> {
        validate_task_id(id)?;
        self.clear_recovery_for(id)?;
        match fs::remove_file(self.leases.join(format!("{id}.json"))) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if self
            .legacy_lease()?
            .is_some_and(|lease| lease.task_id == id)
        {
            match self.clear_lease() {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn all_leases(&self) -> io::Result<Vec<Lease>> {
        let mut paths = Vec::new();
        for entry in fs::read_dir(&self.leases)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                paths.push(path);
            }
        }
        paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        let mut leases = Vec::with_capacity(paths.len());
        for path in paths {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| io::Error::other("invalid lease filename"))?;
            validate_task_id(stem)?;
            let Some(lease) = read_json::<Lease>(&path, 64 * 1024)? else {
                continue;
            };
            if lease.task_id != stem {
                return Err(io::Error::other("lease filename does not match task_id"));
            }
            validate_lease(&lease)?;
            leases.push(lease);
        }
        if let Some(legacy) = self.legacy_lease()?
            && !leases.iter().any(|l| l.task_id == legacy.task_id)
        {
            leases.push(legacy);
        }
        Ok(leases)
    }

    pub fn worker_health_for(&self, id: &str) -> io::Result<Option<WorkerHealth>> {
        validate_task_id(id)?;
        if let Some(health) =
            read_json::<WorkerHealth>(&self.health.join(format!("{id}.json")), 64 * 1024)?
        {
            return Ok(Some(health));
        }
        Ok(self.worker_health()?.filter(|h| h.task_id == id))
    }

    pub fn set_worker_health_for(&self, value: &WorkerHealth) -> io::Result<()> {
        validate_task_id(&value.task_id)?;
        write_json(&self.health.join(format!("{}.json", value.task_id)), value)
    }

    pub fn recovery_diagnostic_for(&self, id: &str) -> io::Result<Option<RecoveryDiagnostic>> {
        validate_task_id(id)?;
        if let Some(diag) =
            read_json::<RecoveryDiagnostic>(&self.recovery.join(format!("{id}.json")), 64 * 1024)?
        {
            return Ok(Some(diag));
        }
        Ok(self
            .recovery_diagnostic()?
            .filter(|d| d.task_id.as_deref() == Some(id)))
    }

    pub fn record_recovery_for(&self, id: &str, status: &str, reason: &str) -> io::Result<()> {
        validate_task_id(id)?;
        let previous = self
            .recovery_diagnostic_for(id)?
            .filter(|d| d.task_id.as_deref() == Some(id));
        let attempts = previous.map_or(1, |d| d.attempts.saturating_add(1));
        let retry = (2u64.saturating_pow(attempts.min(8))).min(300);
        write_json(
            &self.recovery.join(format!("{id}.json")),
            &RecoveryDiagnostic {
                task_id: Some(id.to_owned()),
                status: status.to_owned(),
                reason: crate::guard::truncate_utf8(reason, 4096, "..."),
                attempts,
                next_retry_unix: unix_now().saturating_add(retry),
            },
        )
    }

    pub fn clear_recovery_for(&self, id: &str) -> io::Result<()> {
        validate_task_id(id)?;
        for path in [
            self.health.join(format!("{id}.json")),
            self.recovery.join(format!("{id}.json")),
        ] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn all_recovery_diagnostics(&self) -> io::Result<Vec<RecoveryDiagnostic>> {
        let mut paths = Vec::new();
        for entry in fs::read_dir(&self.recovery)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                paths.push(path);
            }
        }
        paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        let mut diagnostics = Vec::with_capacity(paths.len());
        for path in paths {
            if let Some(diag) = read_json::<RecoveryDiagnostic>(&path, 64 * 1024)? {
                diagnostics.push(diag);
            }
        }
        if let Some(legacy) = self.recovery_diagnostic()? {
            let duplicated = legacy
                .task_id
                .as_deref()
                .is_some_and(|id| diagnostics.iter().any(|d| d.task_id.as_deref() == Some(id)));
            if !duplicated {
                diagnostics.push(legacy);
            }
        }
        Ok(diagnostics)
    }

    pub fn batch_checkpoint_path(&self, batch_id: &str) -> io::Result<PathBuf> {
        validate_batch_id(batch_id)?;
        Ok(self.batches.join(format!("{batch_id}.json")))
    }

    pub fn batch_scheduler_log_path(&self, batch_id: &str) -> io::Result<PathBuf> {
        validate_batch_id(batch_id)?;
        Ok(self
            .batches
            .join(format!("{batch_id}.scheduler.stderr.log")))
    }

    fn manifest_path(&self, hash: &str) -> io::Result<PathBuf> {
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other("invalid checkpoint manifest hash"));
        }
        Ok(self.batches.join(format!("{hash}.manifest")))
    }

    /// Progress updates use the small record directly. Full reads and resume also
    /// verify and hydrate the saved manifest, including legacy inline manifests.
    pub fn batch_progress(&self, batch_id: &str) -> io::Result<Option<BatchCheckpoint>> {
        let path = self.batch_checkpoint_path(batch_id)?;
        let cp = read_json::<BatchCheckpoint>(&path, crate::budgets::REPORT_BYTES)?;
        if let Some(cp) = &cp {
            if cp.batch_id != batch_id {
                return Err(io::Error::other("batch checkpoint ID mismatch"));
            }
            if cp.manifest_external
                && (cp.manifest_json.is_some()
                    || !fs::symlink_metadata(self.manifest_path(&cp.manifest_hash)?)?.is_file())
            {
                return Err(io::Error::other("invalid saved batch manifest"));
            }
        }
        Ok(cp)
    }

    pub fn batch_checkpoint(&self, batch_id: &str) -> io::Result<Option<BatchCheckpoint>> {
        let mut cp = self.batch_progress(batch_id)?;
        if let Some(cp) = &mut cp
            && cp.manifest_external
        {
            let path = self.manifest_path(&cp.manifest_hash)?;
            cp.manifest_json = read_json(&path, crate::budgets::REPORT_BYTES)?;
            if cp.saved_manifest_hash() != cp.manifest_hash {
                return Err(io::Error::other("saved batch manifest hash mismatch"));
            }
            cp.manifest_external = false;
        }
        Ok(cp)
    }

    /// Publish immutable data first. A crash before the atomic progress rename
    /// leaves the previous revision and its manifest readable together.
    pub fn prepare_batch_manifest(&self, cp: &mut BatchCheckpoint) -> io::Result<()> {
        if let Some(manifest) = &cp.manifest_json {
            let encoded = crate::budgets::encode_json(manifest, crate::budgets::REPORT_BYTES)?;
            cp.manifest_hash = crate::read_output::sha256_hex(&encoded);
            if cp.schema_version >= 2 && encoded.len() >= 64 * 1024 {
                write_atomic(&self.manifest_path(&cp.manifest_hash)?, &encoded)?;
                cp.manifest_external = true;
                cp.manifest_json = None;
            }
        }
        Ok(())
    }

    pub fn set_batch_checkpoint(&self, checkpoint: &BatchCheckpoint) -> io::Result<PathBuf> {
        let path = self.batch_checkpoint_path(&checkpoint.batch_id)?;
        let bytes = crate::budgets::encode_json(checkpoint, crate::budgets::REPORT_BYTES)?;
        write_atomic(&path, &bytes)?;
        let next = self.batch_changed.borrow().wrapping_add(1);
        self.batch_changed.send_replace(next);
        self.batch_summaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&path);
        Ok(path)
    }

    pub fn subscribe_batch_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.batch_changed.subscribe()
    }

    pub fn batch_state_token(checkpoint: &BatchCheckpoint) -> String {
        let bytes = serde_json::to_vec(checkpoint).unwrap_or_default();
        crate::read_output::sha256_hex(&bytes)
    }

    fn batch_paths(&self) -> io::Result<BTreeMap<PathBuf, fs::DirEntry>> {
        let mut paths = BTreeMap::new();
        for entry in fs::read_dir(&self.batches)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                paths.insert(path, entry);
            }
        }
        Ok(paths)
    }

    pub fn list_batch_summaries(&self) -> io::Result<Vec<BatchSummary>> {
        let paths = self.batch_paths()?;
        self.batch_summaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|path, _| paths.contains_key(path));
        let mut summaries = Vec::with_capacity(paths.len());
        for (path, entry) in paths {
            let id = path
                .file_stem()
                .and_then(|v| v.to_str())
                .unwrap_or_default();
            if validate_batch_id(id).is_err() {
                continue;
            }
            match self.cached_batch_summary(&path, entry, id) {
                Ok(Some(summary)) => summaries.push(summary),
                Ok(None) => continue,
                Err(_) => summaries.push(BatchSummary {
                    batch_id: id.to_owned(),
                    status: "unreadable".into(),
                    ..Default::default()
                }),
            }
        }
        Ok(summaries)
    }

    fn cached_batch_summary(
        &self,
        path: &Path,
        entry: fs::DirEntry,
        id: &str,
    ) -> io::Result<Option<BatchSummary>> {
        let metadata = entry.metadata()?;
        let modified = metadata.modified()?;
        let size = metadata.len();
        if let Some(cached) = self
            .batch_summaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            && metadata.is_file()
            && cached.modified == modified
            && cached.size == size
        {
            return Ok(Some(cached.summary.clone()));
        }
        // Do not hold the cache lock during legacy manifest reads or validation.
        let Some(cp) = self.batch_progress(id)? else {
            return Ok(None);
        };
        let summary = BatchSummary::from(cp);
        self.batch_summaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                path.to_owned(),
                CachedSummary {
                    modified,
                    size,
                    summary: summary.clone(),
                },
            );
        Ok(Some(summary))
    }

    /// Bound the complete list while building it, even for long-lived gateways.
    pub fn batch_history_json(&self) -> io::Result<Vec<u8>> {
        let mut output = vec![b'['];
        for path in self.batch_paths()?.keys() {
            let id = path
                .file_stem()
                .and_then(|v| v.to_str())
                .unwrap_or_default();
            if let Some(cp) = self.batch_checkpoint(id)? {
                if output.len() > 1 {
                    output.push(b',');
                }
                let remaining = crate::budgets::HTTP_BODY_BYTES.saturating_sub(output.len() + 1);
                let encoded = crate::budgets::encode_json(&cp, remaining).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData,
                        "batch history exceeds the response budget. Use task batch-status --summary or specify a batch ID")
                })?;
                output.extend_from_slice(&encoded);
            }
        }
        output.push(b']');
        Ok(output)
    }

    pub fn list_batch_checkpoints(&self) -> io::Result<Vec<BatchCheckpoint>> {
        Ok(serde_json::from_slice(&self.batch_history_json()?)?)
    }

    pub fn full_report_path(&self, id: &str) -> io::Result<PathBuf> {
        validate_task_id(id)?;
        Ok(self.reports.join(format!("{id}.json")))
    }

    pub fn completed_report(&self, id: &str) -> io::Result<Option<DelegateReport>> {
        validate_task_id(id)?;
        let report: Option<DelegateReport> = read_json(
            &self.reports.join(format!("{id}.compact.json")),
            crate::budgets::REPORT_BYTES,
        )?;
        report.map(DelegateReport::bounded_for_storage).transpose()
    }

    pub fn set_completed_report(&self, report: &DelegateReport) -> io::Result<DelegateReport> {
        validate_task_id(&report.task_id)?;
        let compact = report.clone().bounded_for_storage()?;
        let bytes = crate::budgets::encode_json(&compact, crate::budgets::COMPACT_REPORT_BYTES)?;
        write_atomic(
            &self
                .reports
                .join(format!("{}.compact.json", report.task_id)),
            &bytes,
        )?;
        Ok(compact)
    }

    pub fn cooldowns(&self) -> io::Result<BTreeMap<String, u64>> {
        let _guard = self.cooldown_lock.lock().expect("cooldown lock");
        let now = Utc::now();
        Ok(self
            .load_cooldowns()?
            .into_iter()
            .filter_map(|(model, until)| {
                let millis = (until - now).num_milliseconds();
                (millis > 0).then(|| (model, (millis as u64).div_ceil(1000)))
            })
            .collect())
    }

    pub fn record_cooldown(&self, model: &str, retry_after_sec: u64) -> io::Result<()> {
        let model = normalize_model(model);
        if model.is_empty() || model.len() > 128 || model.chars().any(char::is_control) {
            return Err(io::Error::other("invalid model name"));
        }
        let _guard = self.cooldown_lock.lock().expect("cooldown lock");
        let now = Utc::now();
        let until = now + TimeDelta::seconds(retry_after_sec.clamp(1, 86400) as i64);
        let mut cooldowns = self.load_cooldowns()?;
        cooldowns.retain(|_, until| *until > now);
        cooldowns
            .entry(model)
            .and_modify(|value| *value = (*value).max(until))
            .or_insert(until);
        let persisted: BTreeMap<_, _> = cooldowns
            .into_iter()
            .map(|(model, until)| (model, until.to_rfc3339()))
            .collect();
        write_json(&self.dir.join(COOLDOWNS), &persisted)
    }

    fn load_cooldowns(&self) -> io::Result<BTreeMap<String, DateTime<Utc>>> {
        let persisted: BTreeMap<String, String> =
            read_json(&self.dir.join(COOLDOWNS), 256 * 1024)?.unwrap_or_default();
        persisted
            .into_iter()
            .map(|(model, until)| Ok((model, until.parse().map_err(io::Error::other)?)))
            .collect()
    }
}

mod datetime {
    use crate::clock::{DateTime, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        value: &DateTime<Utc>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_rfc3339())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<DateTime<Utc>, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

pub fn normalize_model(model: &str) -> String {
    model
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn validate_lease(lease: &Lease) -> io::Result<()> {
    validate_task_id(&lease.task_id)?;
    if !lease.original_root.is_absolute() || !lease.active_root.is_absolute() {
        return Err(io::Error::other("invalid isolation lease roots"));
    }
    if let Some(isolation) = &lease.isolation
        && (isolation.branch != format!("gemlatch/{}", lease.task_id)
            || !isolation.worktree_path.is_absolute()
            || !isolation.repo_root.is_absolute()
            || isolation.worktree_path.file_name().and_then(|p| p.to_str()) != Some(&lease.task_id)
            || isolation.worktree_path.starts_with(&isolation.repo_root)
            || !lease.active_root.starts_with(&isolation.worktree_path))
    {
        return Err(io::Error::other("invalid isolation lease worktree"));
    }
    Ok(())
}

pub fn validate_batch_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.len() > 96
        || id.starts_with('.')
        || id.contains("..")
        || id.contains('/')
        || id.contains('\\')
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(io::Error::other("invalid batch ID"));
    }
    Ok(())
}

pub fn validate_task_id(id: &str) -> io::Result<()> {
    if id.len() < 3
        || id.len() > 80
        || !(id.starts_with("t_") || id.starts_with("task_"))
        || !id.split_once('_').is_some_and(|(_, suffix)| {
            suffix
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'_')
        })
    {
        return Err(io::Error::other("invalid task ID"));
    }
    Ok(())
}

pub fn new_managed_id() -> String {
    use std::fmt::Write as _;

    let mut bytes = [0u8; 16];
    rand::fill(&mut bytes);
    let mut id = String::from("t_");
    for byte in bytes {
        write!(id, "{byte:02x}").expect("writing to String");
    }
    id
}

pub fn make_directory(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if metadata.file_attributes() & 0x0400 != 0 {
                    return Err(io::Error::other(
                        "runtime path must not be a link or reparse point",
                    ));
                }
            }
        }
        Ok(_) => {
            return Err(io::Error::other(
                "runtime path must be an ordinary directory",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir_all(path)?,
        Err(error) => return Err(error),
    }
    let canonical = fs::canonicalize(path)?;
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let expected = fs::canonicalize(parent)?.join(name);
        #[cfg(windows)]
        let same_path = canonical
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected.to_string_lossy());
        #[cfg(not(windows))]
        let same_path = canonical == expected;
        if !same_path {
            return Err(io::Error::other(
                "runtime directory resolves through a link",
            ));
        }
    }
    Ok(canonical)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing runtime directory"))?;
    let mut file = NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

fn read_json<T: DeserializeOwned>(path: &Path, limit: usize) -> io::Result<Option<T>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Err(io::Error::other("runtime record must be a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    read_json_contents(path, limit)
}

fn read_json_contents<T: DeserializeOwned>(path: &Path, limit: usize) -> io::Result<Option<T>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        // A concurrent release may remove the lease after the metadata check.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::other("runtime record exceeds its size limit"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::from)
}

pub fn worker_may_be_alive(pid: u32, recorded_identity: Option<&str>) -> bool {
    if !process_alive(pid) {
        return false;
    }
    match (recorded_identity, process_identity(pid)) {
        (Some(expected), Some(current)) => expected == current,
        _ => true, // permission or inspection failure is not proof of PID reuse
    }
}

/// Process start identity prevents a recycled PID from owning an old lease.
#[cfg(windows)]
pub fn process_identity(pid: u32) -> Option<String> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME},
        System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut created: FILETIME = std::mem::zeroed();
        let mut exited: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user);
        CloseHandle(handle);
        (ok != 0).then(|| format!("{pid}:{}:{}", created.dwHighDateTime, created.dwLowDateTime))
    }
}
#[cfg(target_os = "linux")]
pub fn process_identity(pid: u32) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = text.rsplit_once(") ")?.1;
    let started = fields.split_whitespace().nth(19)?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(format!("{}:{pid}:{started}", boot.trim()))
}
#[cfg(all(unix, not(target_os = "linux")))]
pub fn process_identity(pid: u32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    let started = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !started.trim().is_empty())
        .then(|| format!("{pid}:{}", started.trim()))
}

#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return false;
    }
    // A process that denies inspection may still own the lease.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return io::Error::last_os_error().kind() == io::ErrorKind::PermissionDenied;
        }
        let mut exit = 0;
        let alive = GetExitCodeProcess(handle, &mut exit) != 0 && exit == 259;
        CloseHandle(handle);
        alive
    }
}

#[cfg(test)]
mod tests {
    use super::{make_directory, read_json, read_json_contents};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn runtime_record_removed_after_metadata_is_absent() {
        let temp = tempdir().unwrap();
        let record = temp.path().join("lease.json");
        fs::write(&record, b"{}").unwrap();
        assert!(fs::symlink_metadata(&record).unwrap().file_type().is_file());
        fs::remove_file(&record).unwrap();

        // Exercise the open immediately following read_json's metadata check.
        assert_eq!(
            read_json_contents::<serde_json::Value>(&record, 64).unwrap(),
            None
        );
    }

    #[test]
    fn runtime_record_read_still_rejects_invalid_records() {
        let temp = tempdir().unwrap();
        assert!(read_json::<serde_json::Value>(temp.path(), 64).is_err());
        assert!(read_json_contents::<serde_json::Value>(temp.path(), 64).is_err());

        let record = temp.path().join("lease.json");
        fs::write(&record, b"invalid json").unwrap();
        assert!(read_json::<serde_json::Value>(&record, 64).is_err());
        fs::write(&record, b"{}").unwrap();
        assert!(read_json::<serde_json::Value>(&record, 1).is_err());
        assert_eq!(
            read_json::<serde_json::Value>(&record, 64).unwrap(),
            Some(serde_json::json!({}))
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_runtime_directory() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("target");
        let link = temp.path().join("link");
        fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(make_directory(&link).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn accepts_existing_directory_with_different_input_case() {
        let temp = tempdir().unwrap();
        let actual = temp.path().join("GemLatch");
        fs::create_dir(&actual).unwrap();
        let requested = temp.path().join("gemlatch");
        assert_eq!(
            make_directory(&requested).unwrap(),
            fs::canonicalize(actual).unwrap()
        );
    }

    #[cfg(windows)]
    #[test]
    fn rejects_junction_runtime_directory() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("target");
        let junction = temp.path().join("junction");
        fs::create_dir(&target).unwrap();
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let err = make_directory(&junction).unwrap_err();
        let _ = fs::remove_dir(&junction);
        assert!(
            err.to_string().contains("ordinary directory")
                || err.to_string().contains("reparse point"),
            "{err}"
        );
    }
}

/// Kernel-owned exclusive lock: crashes release ownership without stale lock deletion.
pub struct WorkspaceLock {
    _file: fs::File,
}
impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        // On Unix the lock belongs to the open file description. A child
        // concurrently starting up may still hold an inherited descriptor,
        // so closing our descriptor alone need not release ownership yet.
        if let Err(error) = self._file.unlock() {
            eprintln!("workspace lock release failed: {error}");
        }
    }
}
impl WorkspaceLock {
    pub fn acquire(root: &Path) -> io::Result<Self> {
        let canonical = fs::canonicalize(root)?;
        let identity = canonical.to_string_lossy().into_owned();
        #[cfg(windows)]
        let identity = identity.to_lowercase();
        Self::acquire_named("workspace", &identity)
    }

    pub fn acquire_batch(port: u16, batch_id: &str) -> io::Result<Self> {
        validate_batch_id(batch_id)?;
        #[cfg(windows)]
        let batch_id = batch_id.to_ascii_lowercase();
        Self::acquire_named("batch", &format!("{port}/{batch_id}"))
    }

    fn acquire_named(kind: &str, identity: &str) -> io::Result<Self> {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(identity.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let directory = std::env::temp_dir().join(format!("gemlatch-{kind}-locks"));
        make_directory(&directory)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join(format!("{digest}.lock")))?;
        file.try_lock().map_err(|e| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{kind} already owned by another process: {e}"),
            )
        })?;
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    #[test]
    fn workspace_lock_rejects_second_owner_and_releases() {
        let temp = tempfile::tempdir().unwrap();
        let first = WorkspaceLock::acquire(temp.path()).unwrap();
        assert!(WorkspaceLock::acquire(temp.path()).is_err());
        drop(first);
        assert!(WorkspaceLock::acquire(temp.path()).is_ok());
    }
    #[cfg(unix)]
    #[test]
    fn workspace_lock_release_does_not_wait_for_inherited_descriptor() {
        let temp = tempfile::tempdir().unwrap();
        let owner = WorkspaceLock::acquire(temp.path()).unwrap();
        // dup shares the same open file description, as does a descriptor
        // inherited across fork before the child's close-on-exec runs.
        let inherited = owner._file.try_clone().unwrap();
        drop(owner);
        let next = WorkspaceLock::acquire(temp.path()).unwrap();
        drop(inherited);
        assert!(WorkspaceLock::acquire(temp.path()).is_err());
        drop(next);
        assert!(WorkspaceLock::acquire(temp.path()).is_ok());
    }
    #[test]
    fn process_identity_and_recovery_backoff_survive_reopen() {
        assert!(process_identity(std::process::id()).is_some());
        assert_eq!(
            process_identity(std::process::id()),
            process_identity(std::process::id())
        );
        let temp = tempfile::tempdir().unwrap();
        let runtime = RuntimeState::open(temp.path(), 3006).unwrap();
        runtime
            .record_recovery(Some("t_abc"), "blocked", "test failure")
            .unwrap();
        runtime
            .record_recovery(Some("t_abc"), "blocked", "test failure 2")
            .unwrap();
        let reopened = RuntimeState::open(temp.path(), 3006).unwrap();
        let record = reopened.recovery_diagnostic().unwrap().unwrap();
        assert_eq!(record.attempts, 2);
        assert_eq!(record.reason, "test failure 2");
        assert!(record.next_retry_unix >= unix_now());
    }

    #[test]
    fn per_task_leases_health_and_recovery_are_isolated_with_legacy_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = RuntimeState::open(temp.path(), 3007).unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();

        let mk_lease = |id: &str| Lease {
            task_id: id.to_owned(),
            original_root: root.clone(),
            active_root: root.clone(),
            worker_pid: None,
            expires_at: Utc::now() + TimeDelta::seconds(300),
            isolation: None,
        };

        let lease_a = mk_lease("t_aaaa");
        let lease_b = mk_lease("t_bbbb");
        let lease_legacy = mk_lease("t_cccc");

        runtime.set_lease_for(&lease_a).unwrap();
        runtime.set_lease_for(&lease_b).unwrap();
        runtime.set_lease(&lease_legacy).unwrap();

        assert_eq!(
            runtime.lease_for("t_aaaa").unwrap().unwrap().task_id,
            "t_aaaa"
        );
        assert_eq!(
            runtime.lease_for("t_bbbb").unwrap().unwrap().task_id,
            "t_bbbb"
        );
        assert_eq!(
            runtime.lease_for("t_cccc").unwrap().unwrap().task_id,
            "t_cccc"
        );
        let all_ids: Vec<String> = runtime
            .all_leases()
            .unwrap()
            .into_iter()
            .map(|l| l.task_id)
            .collect();
        assert_eq!(all_ids, vec!["t_aaaa", "t_bbbb", "t_cccc"]);

        let health_a = WorkerHealth {
            task_id: "t_aaaa".into(),
            phase: "running".into(),
            ..Default::default()
        };
        let health_legacy = WorkerHealth {
            task_id: "t_cccc".into(),
            phase: "legacy".into(),
            ..Default::default()
        };
        runtime.set_worker_health_for(&health_a).unwrap();
        runtime.set_worker_health(&health_legacy).unwrap();
        assert_eq!(runtime.worker_health_for("t_aaaa").unwrap(), Some(health_a));
        assert_eq!(runtime.worker_health_for("t_bbbb").unwrap(), None);
        assert_eq!(
            runtime.worker_health_for("t_cccc").unwrap(),
            Some(health_legacy)
        );

        runtime
            .record_recovery_for("t_aaaa", "retrying", "err a1")
            .unwrap();
        runtime
            .record_recovery_for("t_aaaa", "retrying", "err a2")
            .unwrap();
        runtime
            .record_recovery(Some("t_cccc"), "blocked", "legacy err")
            .unwrap();
        assert_eq!(
            runtime
                .recovery_diagnostic_for("t_aaaa")
                .unwrap()
                .unwrap()
                .attempts,
            2
        );
        assert_eq!(
            runtime
                .recovery_diagnostic_for("t_cccc")
                .unwrap()
                .unwrap()
                .reason,
            "legacy err"
        );
        let all_rec = runtime.all_recovery_diagnostics().unwrap();
        assert_eq!(all_rec.len(), 2);

        // Clearing task A leaves task B and legacy task C intact.
        runtime.clear_lease_for("t_aaaa").unwrap();
        assert!(runtime.lease_for("t_aaaa").unwrap().is_none());
        assert!(runtime.worker_health_for("t_aaaa").unwrap().is_none());
        assert!(runtime.recovery_diagnostic_for("t_aaaa").unwrap().is_none());
        assert!(runtime.lease_for("t_bbbb").unwrap().is_some());
        assert!(runtime.lease_for("t_cccc").unwrap().is_some());

        // Clearing legacy task C removes legacy lease + recovery.
        runtime.clear_lease_for("t_cccc").unwrap();
        assert!(runtime.legacy_lease().unwrap().is_none());
        assert!(runtime.lease_for("t_cccc").unwrap().is_none());
    }

    #[test]
    fn batch_checkpoint_roundtrip_and_id_validation() {
        for bad in [
            "",
            ".hidden",
            "../escape",
            "a..b",
            "a/b",
            "a\\b",
            "bad space",
            &"x".repeat(97),
        ] {
            assert!(validate_batch_id(bad).is_err(), "expected err for {bad:?}");
        }
        assert!(validate_batch_id("batch_2026-12-15.v1").is_ok());

        let temp = tempfile::tempdir().unwrap();
        let runtime = RuntimeState::open(temp.path(), 3008).unwrap();
        let cp1 = BatchCheckpoint {
            schema_version: BATCH_CHECKPOINT_SCHEMA_VERSION,
            batch_id: "batch-01".into(),
            status: "running".into(),
            max_parallel: 2,
            manifest_hash: "deadbeef".into(),
            items: vec![BatchCheckpointItem {
                id: "item-1".into(),
                index: 0,
                task_id: Some("t_1111".into()),
                status: "running".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let cp2 = BatchCheckpoint {
            schema_version: BATCH_CHECKPOINT_SCHEMA_VERSION,
            batch_id: "batch-02".into(),
            status: "completed".into(),
            max_parallel: 4,
            manifest_hash: "cafebabe".into(),
            ..Default::default()
        };

        let path1 = runtime.set_batch_checkpoint(&cp1).unwrap();
        assert_eq!(path1, runtime.batch_checkpoint_path("batch-01").unwrap());
        runtime.set_batch_checkpoint(&cp2).unwrap();

        let loaded = runtime.batch_checkpoint("batch-01").unwrap().unwrap();
        assert_eq!(loaded.schema_version, BATCH_CHECKPOINT_SCHEMA_VERSION);
        assert_eq!(loaded.batch_id, "batch-01");
        assert_eq!(loaded.items, cp1.items);

        let listed: Vec<String> = runtime
            .list_batch_checkpoints()
            .unwrap()
            .into_iter()
            .map(|c| c.batch_id)
            .collect();
        assert_eq!(listed, vec!["batch-01", "batch-02"]);
    }
}
