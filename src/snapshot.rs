use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::clock::Local;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::sandbox::{SandboxError, SandboxPath};

const TRASH_DIR: &str = ".mcp-trash";
const SNAPSHOT_RETENTION: usize = 20;
const MANIFEST_FILE: &str = "manifest.json";
const CONTENT_DIR: &str = "content";
const JOURNAL: &str = "restore.json";
const PATCH: &str = "patch.json";
const PREPARED: &str = "prepared.json";
const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 4096;

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("invalid snapshot id: {0}")]
    InvalidSnapshotId(String),
    #[error("invalid relative path in snapshot manifest: {0}")]
    InvalidManifestPath(PathBuf),
    #[error("snapshot target is not a regular file: {0}")]
    NotAFile(PathBuf),
    #[error("snapshot directory contains an unsafe symbolic link: {0}")]
    UnsafeSymlink(PathBuf),
    #[error("no snapshots are available to restore")]
    NoSnapshots,
    #[error("snapshot integrity check failed: {0}")]
    Integrity(PathBuf),
    #[error("unfinished restore: retry snapshot {0} before other mutations")]
    PendingRestore(String),
    #[error("restore did not complete: {0}")]
    RestoreIncomplete(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SnapshotManifest {
    files: Vec<SnapshotEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SnapshotEntry {
    original_relative_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_absolute_path: Option<String>,
    existed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestoreReport {
    pub snapshot_id: String,
    pub status: String,
    pub pending: bool,
    pub journal_path: PathBuf,
    pub files: Vec<RestoreFileResult>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RestoreSummary {
    pub snapshot_id: String,
    pub status: String,
    pub pending: bool,
    pub journal_path: PathBuf,
    pub file_count: usize,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestoreFileResult {
    pub path: PathBuf,
    pub state: String,
    #[serde(default)]
    pub current_state: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileState {
    sha256: String,
    readonly: bool,
    mode: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RestoreEntry {
    source: SnapshotEntry,
    before: Option<FileState>,
    desired: Option<FileState>,
    attempted: bool,
    result: RestoreFileResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staged: Option<PathBuf>,
}

/// The full plan is immutable during replacement. Each synced byte authorizes
/// one more entry, in order, so recovery also covers a crash during rename.
struct Progress(File);

impl Progress {
    fn new(dir: &Path, name: &str) -> Result<Self, SnapshotError> {
        let path = dir.join(name);
        atomic_json(&path, &[])?;
        Ok(Self(OpenOptions::new().append(true).open(path)?))
    }

    fn advance(&mut self) -> io::Result<()> {
        self.0.write_all(b"+")?;
        self.0.sync_all()
    }
}

pub(crate) struct PatchTransaction<'a> {
    manager: &'a SnapshotManager,
    _lock: File,
    dir: PathBuf,
    journal: RestoreJournal,
    progress: Progress,
}

impl PatchTransaction<'_> {
    pub(crate) fn id(&self) -> &str {
        &self.journal.snapshot_id
    }

    pub(crate) fn before_write(&mut self, index: usize) -> io::Result<()> {
        self.progress.advance()?;
        self.journal.entries[index].attempted = true;
        Ok(())
    }

    pub(crate) fn commit(&self) -> Result<(), SnapshotError> {
        for entry in &self.journal.entries {
            if file_state(&entry.result.path)? != entry.desired {
                return Err(SnapshotError::Integrity(entry.result.path.clone()));
            }
            sync_parent(&entry.result.path)?;
        }
        fs::rename(self.dir.join(PREPARED), self.dir.join(MANIFEST_FILE))?;
        let _ = fs::remove_file(self.dir.join(PATCH));
        let _ = fs::remove_file(self.dir.join("patch.progress"));
        // Publication is the commit point. A retention failure must never undo it.
        if let Err(error) = sync_parent(&self.dir.join(MANIFEST_FILE)) {
            eprintln!("snapshot directory sync failed: {error}");
        }
        if let Err(error) = self
            .manager
            .cleanup_old_snapshots(self.dir.parent().expect("snapshot root"))
        {
            eprintln!("snapshot retention failed: {error}");
        }
        Ok(())
    }

    pub(crate) fn abort(mut self, written: usize) -> Result<RestoreReport, SnapshotError> {
        for entry in &mut self.journal.entries[written..] {
            entry.attempted = false;
        }
        self.manager.recover_patch(&self.dir, &mut self.journal)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RestoreJournal {
    version: u32,
    snapshot_id: String,
    status: String,
    entries: Vec<RestoreEntry>,
    error: Option<String>,
}

impl RestoreJournal {
    fn pending(&self) -> bool {
        !matches!(self.status.as_str(), "restored" | "compensated")
    }

    fn report(&self, path: PathBuf) -> RestoreReport {
        RestoreReport {
            snapshot_id: self.snapshot_id.clone(),
            status: self.status.clone(),
            pending: self.pending(),
            journal_path: path,
            files: self
                .entries
                .iter()
                .map(|entry| {
                    let mut result = entry.result.clone();
                    result.current_state = match file_state(&result.path) {
                        Ok(current) if current == entry.before => "before_restore",
                        Ok(current) if current == entry.desired => "snapshot",
                        Ok(_) => "conflict",
                        Err(_) => "unknown",
                    }
                    .into();
                    result
                })
                .collect(),
            error: self.error.clone(),
        }
    }
}

/// Stores pre-write copies and restores files from a selected snapshot.
#[derive(Clone, Debug)]
pub struct SnapshotManager {
    sandbox: SandboxPath,
}

impl SnapshotManager {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, SnapshotError> {
        Ok(Self {
            sandbox: SandboxPath::new(root)?,
        })
    }

    pub fn with_sandbox(sandbox: SandboxPath) -> Self {
        Self { sandbox }
    }

    pub fn create_snapshot(&self, files: &[PathBuf]) -> Result<String, SnapshotError> {
        let trash_root = self.trash_root(true)?;
        let _lock = self.operation_lock(&trash_root)?;
        let (id, _) = self.capture(&trash_root, files, MANIFEST_FILE)?;
        self.cleanup_old_snapshots(&trash_root)?;
        Ok(id)
    }

    fn capture(
        &self,
        trash_root: &Path,
        files: &[PathBuf],
        name: &str,
    ) -> Result<(String, SnapshotManifest), SnapshotError> {
        self.ensure_no_pending_restore()?;
        if files.len() > MAX_FILES {
            return Err(io::Error::other("too many snapshot files").into());
        }
        let (snapshot_id, snapshot_dir) = self.create_snapshot_dir(trash_root)?;

        let result = (|| {
            let mut manifest = SnapshotManifest { files: Vec::new() };
            for (index, requested_path) in files.iter().enumerate() {
                let resolved = self.sandbox.resolve_for_write(requested_path)?;
                let (relative, original_absolute_path) = if let Ok(rel) =
                    resolved.strip_prefix(self.sandbox.root())
                {
                    let rel = rel.to_path_buf();
                    validate_relative_path(&rel)?;
                    (rel, None)
                } else if self.sandbox.is_unrestricted() {
                    let abs = crate::sandbox::strip_verbatim_prefix(&resolved)
                        .display()
                        .to_string();
                    let file_name = resolved
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case(TRASH_DIR))
                        .unwrap_or_else(|| "file".to_owned());
                    let safe_rel = PathBuf::from(format!("external/{index}_{file_name}"));
                    validate_relative_path(&safe_rel)?;
                    (safe_rel, Some(abs))
                } else {
                    return Err(SandboxError::OutsideRoot(resolved).into());
                };

                let exists = match fs::metadata(&resolved) {
                    Ok(metadata) if metadata.is_file() => true,
                    Ok(_) => return Err(SnapshotError::NotAFile(resolved)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                    Err(error) => return Err(error.into()),
                };

                let mut sha256 = None;
                if exists {
                    let backup = snapshot_dir.join(CONTENT_DIR).join(&relative);
                    let parent = backup
                        .parent()
                        .ok_or_else(|| SnapshotError::InvalidManifestPath(relative.clone()))?;
                    fs::create_dir_all(parent)?;
                    let before = file_state(&resolved)?;
                    self.restore_file_atomically(&resolved, &backup, None)?;
                    if file_state(&backup)? != before || file_state(&resolved)? != before {
                        return Err(SnapshotError::Integrity(resolved));
                    }
                    sha256 = before.map(|state| state.sha256);
                }

                manifest.files.push(SnapshotEntry {
                    original_relative_path: relative,
                    original_absolute_path,
                    existed: exists,
                    sha256,
                });
            }

            let manifest_path = snapshot_dir.join(name);
            let manifest_bytes =
                crate::budgets::encode_json(&manifest, MAX_MANIFEST_BYTES as usize)?;
            atomic_json(&manifest_path, &manifest_bytes)?;
            Ok(manifest)
        })();

        match result {
            Ok(manifest) => Ok((snapshot_id, manifest)),
            Err(error) => {
                let _ = fs::remove_dir_all(&snapshot_dir);
                Err(error)
            }
        }
    }

    pub(crate) fn begin_patch(
        &self,
        files: &[PathBuf],
        staged: &[NamedTempFile],
    ) -> Result<PatchTransaction<'_>, SnapshotError> {
        let trash = self.trash_root(true)?;
        let lock = self.operation_lock(&trash)?;
        let (snapshot_id, manifest) = self.capture(&trash, files, PREPARED)?;
        let dir = trash.join(&snapshot_id);
        let mut entries = Vec::with_capacity(files.len());
        for (source, temporary) in manifest.files.into_iter().zip(staged) {
            let path = self.resolve_entry(&source)?;
            let before = if source.existed {
                file_state(&self.backup(&dir.join(CONTENT_DIR), &source.original_relative_path)?)?
            } else {
                None
            };
            let staged = temporary.path().to_path_buf();
            entries.push(RestoreEntry {
                source,
                before,
                desired: file_state(&staged)?,
                attempted: false,
                staged: Some(staged),
                result: RestoreFileResult {
                    path,
                    state: "prepared".into(),
                    current_state: String::new(),
                    error: None,
                },
            });
        }
        let journal = RestoreJournal {
            version: 2,
            snapshot_id,
            status: "applying".into(),
            entries,
            error: None,
        };
        let progress = Progress::new(&dir, "patch.progress")?;
        self.save_journal(&dir.join(PATCH), &journal)?;
        sync_parent(&dir)?;
        Ok(PatchTransaction {
            manager: self,
            _lock: lock,
            dir,
            journal,
            progress,
        })
    }

    fn recover_patch(
        &self,
        dir: &Path,
        journal: &mut RestoreJournal,
    ) -> Result<RestoreReport, SnapshotError> {
        for entry in journal.entries.iter_mut().rev() {
            let result = (|| -> Result<(), SnapshotError> {
                let path = self.resolve_entry(&entry.source)?;
                if path != entry.result.path {
                    return Err(SnapshotError::Integrity(path));
                }
                if let Some(staged) = &entry.staged
                    && staged.parent() == path.parent()
                    && staged
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with(".gemlatch-stage-"))
                    && entry.desired.is_some()
                    && file_state(staged)? == entry.desired
                {
                    fs::remove_file(staged)?;
                }
                if !entry.attempted {
                    return Ok(());
                }
                let current = file_state(&path)?;
                if current == entry.before {
                    return Ok(());
                }
                if current != entry.desired {
                    return Err(io::Error::other(
                        "external edit preserved; resolve conflict before retrying patch recovery",
                    )
                    .into());
                }
                let backup = entry
                    .source
                    .existed
                    .then(|| {
                        self.backup(&dir.join(CONTENT_DIR), &entry.source.original_relative_path)
                    })
                    .transpose()?;
                self.apply_state(backup.as_deref(), &path, &entry.desired, &entry.before)
            })();
            entry.result.error = result.err().map(|e| e.to_string());
            entry.result.state = if entry.result.error.is_some() {
                "blocked"
            } else {
                "compensated"
            }
            .into();
        }
        journal.error = journal.entries.iter().find_map(|e| e.result.error.clone());
        journal.status = if journal.error.is_some() {
            "blocked"
        } else {
            "compensated"
        }
        .into();
        let path = dir.join(PATCH);
        self.save_journal(&path, journal)?;
        if !journal.pending() {
            let _ = fs::remove_dir_all(dir.join(CONTENT_DIR));
            let _ = fs::remove_file(dir.join(PREPARED));
            let _ = fs::remove_file(dir.join("patch.progress"));
            if let Err(error) = self.cleanup_old_snapshots(dir.parent().expect("snapshot root")) {
                eprintln!("snapshot retention failed: {error}");
            }
        }
        Ok(journal.report(path))
    }

    /// Expose the existing selection logic so callers can ledger the exact id.
    pub fn most_recent_id(&self) -> Result<String, SnapshotError> {
        if let Some((_, journal)) = self.pending_journals()?.first() {
            return Ok(journal.snapshot_id.clone());
        }
        self.latest_snapshot_id(&self.trash_root(false)?)
    }

    /// Legacy API preserves failure semantics while including the complete recovery receipt.
    pub fn restore_snapshot(&self, snapshot_id: Option<&str>) -> Result<(), SnapshotError> {
        let report = self.restore_snapshot_detailed(snapshot_id)?;
        if report.status == "restored" {
            Ok(())
        } else {
            Err(SnapshotError::RestoreIncomplete(serde_json::to_string(
                &report,
            )?))
        }
    }

    pub fn restore_snapshot_detailed(
        &self,
        snapshot_id: Option<&str>,
    ) -> Result<RestoreReport, SnapshotError> {
        self.restore_with_hook(snapshot_id, &mut |_, _| Ok(()))
    }

    /// Read-only restart diagnostics; damaged journals fail closed.
    pub fn pending_restores(&self) -> Result<Vec<RestoreReport>, SnapshotError> {
        Ok(self
            .pending_journals()?
            .into_iter()
            .map(|(path, journal)| journal.report(path))
            .collect())
    }

    /// Health diagnostics validate journals without reading target file contents.
    pub fn pending_restore_summaries(&self) -> Result<Vec<RestoreSummary>, SnapshotError> {
        Ok(self
            .pending_journals()?
            .into_iter()
            .map(|(journal_path, journal)| RestoreSummary {
                pending: journal.pending(),
                snapshot_id: journal.snapshot_id,
                status: journal.status,
                journal_path,
                file_count: journal.entries.len(),
                error: journal.error,
            })
            .collect())
    }

    fn pending_journals(&self) -> Result<Vec<(PathBuf, RestoreJournal)>, SnapshotError> {
        let trash = self.trash_root(false)?;
        if !trash.exists() {
            return Ok(Vec::new());
        }
        let mut reports = Vec::new();
        for entry in fs::read_dir(&trash)? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if !valid_snapshot_id(&id) {
                continue;
            }
            let dir = self.snapshot_dir(&trash, &id)?;
            let path = if dir.join(MANIFEST_FILE).try_exists()? {
                dir.join(JOURNAL)
            } else {
                dir.join(PATCH)
            };
            if path.try_exists()? {
                let journal = self.read_journal(&path, &id)?;
                if journal.pending() {
                    reports.push((path, journal));
                }
            }
        }
        Ok(reports)
    }

    pub fn ensure_no_pending_restore(&self) -> Result<(), SnapshotError> {
        if let Some((_, journal)) = self.pending_journals()?.first() {
            return Err(SnapshotError::PendingRestore(journal.snapshot_id.clone()));
        }
        Ok(())
    }

    fn operation_lock(&self, trash: &Path) -> Result<File, SnapshotError> {
        let path = trash.join("snapshot.lock");
        self.reject_symlink_leaf(&path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock()
            .map_err(|e| io::Error::other(format!("snapshot operation busy: {e}")))?;
        Ok(file)
    }

    fn snapshot_dir(&self, trash: &Path, id: &str) -> Result<PathBuf, SnapshotError> {
        let path = trash.join(id);
        self.reject_symlink_leaf(&path)?;
        let canonical = fs::canonicalize(&path)?;
        if !canonical.is_dir() || canonical.parent() != Some(trash) {
            return Err(SnapshotError::InvalidSnapshotId(id.to_owned()));
        }
        Ok(canonical)
    }

    fn resolve_entry(&self, entry: &SnapshotEntry) -> Result<PathBuf, SnapshotError> {
        validate_relative_path(&entry.original_relative_path)?;
        let lexical = if let Some(abs) = &entry.original_absolute_path {
            let path = PathBuf::from(abs);
            if !self.sandbox.is_unrestricted() || !path.is_absolute() {
                return Err(SandboxError::OutsideRoot(path).into());
            }
            path
        } else {
            self.sandbox.root().join(&entry.original_relative_path)
        };
        self.reject_symlink_leaf(&lexical)?;
        let target = self.sandbox.resolve_for_write(&lexical)?;
        if target.starts_with(self.sandbox.root().join(TRASH_DIR)) {
            return Err(SnapshotError::InvalidManifestPath(target));
        }
        Ok(target)
    }

    fn backup(&self, dir: &Path, relative: &Path) -> Result<PathBuf, SnapshotError> {
        self.reject_symlink_leaf(dir)?;
        let path = dir.join(relative);
        self.reject_symlink_leaf(&path)?;
        let resolved = fs::canonicalize(&path)?;
        if !resolved.starts_with(dir) || !resolved.is_file() {
            return Err(SnapshotError::Integrity(path));
        }
        Ok(resolved)
    }

    fn read_journal(&self, path: &Path, id: &str) -> Result<RestoreJournal, SnapshotError> {
        self.reject_symlink_leaf(path)?;
        let mut journal: RestoreJournal =
            serde_json::from_slice(&read_bounded(path, MAX_MANIFEST_BYTES)?)?;
        if !matches!(journal.version, 1 | 2)
            || journal.snapshot_id != id
            || journal.entries.len() > MAX_FILES
            || !matches!(
                journal.status.as_str(),
                "prepared"
                    | "applying"
                    | "restoring"
                    | "compensating"
                    | "restored"
                    | "compensated"
                    | "blocked"
            )
        {
            return Err(SnapshotError::Integrity(path.to_owned()));
        }
        if journal.version == 2 && matches!(journal.status.as_str(), "applying" | "restoring") {
            let progress = path.with_extension("progress");
            self.reject_symlink_leaf(&progress)?;
            let bytes = read_bounded(&progress, journal.entries.len() as u64)?;
            if bytes.iter().any(|b| *b != b'+') {
                return Err(SnapshotError::Integrity(progress));
            }
            for entry in journal.entries.iter_mut().take(bytes.len()) {
                entry.attempted = true;
            }
        }
        let mut targets = HashSet::new();
        for entry in &journal.entries {
            validate_relative_path(&entry.source.original_relative_path)?;
            if !journal.pending() {
                continue;
            }
            let target = self.resolve_entry(&entry.source)?;
            if !targets.insert(target.clone()) || entry.result.path != target {
                return Err(SnapshotError::Integrity(path.to_owned()));
            }
        }
        Ok(journal)
    }

    fn restore_with_hook(
        &self,
        snapshot_id: Option<&str>,
        hook: &mut impl FnMut(&str, usize) -> io::Result<()>,
    ) -> Result<RestoreReport, SnapshotError> {
        let trash = self.trash_root(false)?;
        let _lock = self.operation_lock(&trash)?;
        let id = match snapshot_id {
            Some(id) if valid_snapshot_id(id) => id.to_owned(),
            Some(id) => return Err(SnapshotError::InvalidSnapshotId(id.to_owned())),
            None => self.most_recent_id()?,
        };
        for (_, pending) in self.pending_journals()? {
            if pending.snapshot_id != id {
                return Err(SnapshotError::PendingRestore(pending.snapshot_id));
            }
        }
        let dir = self.snapshot_dir(&trash, &id)?;
        if !dir.join(MANIFEST_FILE).try_exists()? && dir.join(PATCH).try_exists()? {
            let mut patch = self.read_journal(&dir.join(PATCH), &id)?;
            if patch.pending() {
                return self.recover_patch(&dir, &mut patch);
            }
            return Err(SnapshotError::InvalidSnapshotId(id));
        }
        let journal_path = dir.join(JOURNAL);
        if journal_path.try_exists()? {
            let mut journal = self.read_journal(&journal_path, &id)?;
            if journal.pending() {
                // First retry compensates an interrupted operation. A later explicit
                // call starts a fresh restore, so externally edited files are not lost.
                return self.compensate(&dir, &mut journal, hook);
            }
        }
        let manifest_path = dir.join(MANIFEST_FILE);
        self.reject_symlink_leaf(&manifest_path)?;
        let manifest: SnapshotManifest =
            serde_json::from_slice(&read_bounded(&manifest_path, MAX_MANIFEST_BYTES)?)?;
        if manifest.files.len() > MAX_FILES {
            return Err(io::Error::other("too many snapshot files").into());
        }
        let content = dir.join(CONTENT_DIR);
        let mut targets = HashSet::new();
        let mut entries = Vec::new();
        // Complete preflight before changing any target or publishing a transaction.
        for (index, source) in manifest.files.into_iter().enumerate() {
            hook("preflight", index)?;
            let target = self.resolve_entry(&source)?;
            if !targets.insert(target.clone()) {
                return Err(SnapshotError::InvalidManifestPath(target));
            }
            let desired = if source.existed {
                let backup = self.backup(&content, &source.original_relative_path)?;
                let state =
                    file_state(&backup)?.ok_or_else(|| SnapshotError::Integrity(backup.clone()))?;
                if source
                    .sha256
                    .as_ref()
                    .is_some_and(|hash| *hash != state.sha256)
                {
                    return Err(SnapshotError::Integrity(backup));
                }
                Some(state)
            } else {
                None
            };
            let before = file_state(&target)?;
            #[cfg(windows)]
            if before.as_ref().is_some_and(|state| state.readonly) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("read-only restore target: {}", target.display()),
                )
                .into());
            }
            let mut parent = target.parent();
            while let Some(path) = parent {
                if path.exists() {
                    // Exercise directory write permission without modifying a target.
                    let probe = NamedTempFile::new_in(path)?;
                    probe.as_file().sync_all()?;
                    break;
                }
                parent = path.parent();
            }
            entries.push(RestoreEntry {
                before,
                desired,
                source,
                staged: None,
                attempted: false,
                result: RestoreFileResult {
                    path: target,
                    state: "unchanged".into(),
                    current_state: "before_restore".into(),
                    error: None,
                },
            });
        }
        let compensation = dir.join("compensation");
        self.reject_symlink_leaf(&compensation)?;
        fs::create_dir_all(&compensation)?;
        for (index, entry) in entries.iter().enumerate() {
            if entry.before.is_some() {
                let path = compensation.join(index.to_string());
                self.restore_file_atomically(&entry.result.path, &path, None)?;
                if file_state(&path)? != entry.before
                    || file_state(&entry.result.path)? != entry.before
                {
                    return Err(SnapshotError::Integrity(entry.result.path.clone()));
                }
            }
        }
        let mut journal = RestoreJournal {
            version: 2,
            snapshot_id: id,
            status: "restoring".into(),
            entries,
            error: None,
        };
        let mut progress = Progress::new(&dir, "restore.progress")?;
        self.save_journal(&journal_path, &journal)?;
        for index in 0..journal.entries.len() {
            let result = (|| -> Result<(), SnapshotError> {
                hook("restore", index)?;
                let entry = &journal.entries[index];
                let target = self.resolve_entry(&entry.source)?;
                if file_state(&target)? != entry.before {
                    return Err(SnapshotError::Integrity(target));
                }
                progress.advance()?;
                journal.entries[index].attempted = true;
                let entry = &journal.entries[index];
                let backup = if entry.desired.is_some() {
                    Some(self.backup(&content, &entry.source.original_relative_path)?)
                } else {
                    None
                };
                hook("replace", index)?;
                self.apply_state(backup.as_deref(), &target, &entry.before, &entry.desired)?;
                hook("after_replace", index)?;
                journal.entries[index].result.state = "restored".into();
                Ok(())
            })();
            if let Err(error) = result {
                journal.error = Some(error.to_string());
                return self.compensate(&dir, &mut journal, hook);
            }
        }
        journal.status = "restored".into();
        if let Err(error) = self.save_journal(&journal_path, &journal) {
            journal.error = Some(error.to_string());
            return self.compensate(&dir, &mut journal, hook);
        }
        Ok(journal.report(journal_path))
    }

    fn save_journal(&self, path: &Path, journal: &RestoreJournal) -> Result<(), SnapshotError> {
        self.reject_symlink_leaf(path)?;
        atomic_json(
            path,
            &crate::budgets::encode_json(journal, MAX_MANIFEST_BYTES as usize)?,
        )
    }

    fn apply_state(
        &self,
        backup: Option<&Path>,
        target: &Path,
        current: &Option<FileState>,
        expected: &Option<FileState>,
    ) -> Result<(), SnapshotError> {
        if let Some(backup) = backup {
            self.restore_file_atomically(backup, target, Some((current, expected)))?;
        } else {
            if file_state(target)? != *current {
                return Err(SnapshotError::Integrity(target.to_owned()));
            }
            match fs::symlink_metadata(target) {
                Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                    fs::remove_file(target)?
                }
                Ok(_) => return Err(SnapshotError::NotAFile(target.to_owned())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if file_state(target)? != *expected {
            return Err(SnapshotError::Integrity(target.to_owned()));
        }
        sync_parent(target)?;
        Ok(())
    }

    fn compensate(
        &self,
        dir: &Path,
        journal: &mut RestoreJournal,
        hook: &mut impl FnMut(&str, usize) -> io::Result<()>,
    ) -> Result<RestoreReport, SnapshotError> {
        let path = dir.join(JOURNAL);
        journal.status = "compensating".into();
        // The last persisted journal still identifies all potentially changed files.
        let persistence_error = self
            .save_journal(&path, journal)
            .err()
            .map(|e| e.to_string());
        let compensation = dir.join("compensation");
        for index in (0..journal.entries.len()).rev() {
            if !journal.entries[index].attempted {
                continue;
            }
            let result = (|| -> Result<(), SnapshotError> {
                let entry = &journal.entries[index];
                let target = self.resolve_entry(&entry.source)?;
                let current = file_state(&target)?;
                if current == entry.before {
                    return Ok(());
                }
                if current != entry.desired {
                    return Err(io::Error::other("target changed outside restore; resolve conflict before retry; compensation retained").into());
                }
                hook("compensate", index)?;
                let backup = if entry.before.is_some() {
                    Some(self.backup(&compensation, Path::new(&index.to_string()))?)
                } else {
                    None
                };
                self.apply_state(backup.as_deref(), &target, &entry.desired, &entry.before)
            })();
            let entry = &mut journal.entries[index];
            match result {
                Ok(()) => {
                    entry.result.state = "compensated".into();
                    entry.result.error = None;
                }
                Err(error) => {
                    entry.result.state = "blocked".into();
                    entry.result.error = Some(error.to_string());
                }
            }
        }
        journal.status = if persistence_error.is_some()
            || journal.entries.iter().any(|e| e.result.state == "blocked")
        {
            "blocked".into()
        } else {
            "compensated".into()
        };
        if let Some(error) = persistence_error {
            journal.error = Some(format!("journal persistence failed: {error}"));
        }
        if let Err(error) = self.save_journal(&path, journal) {
            journal.status = "blocked".into();
            journal.error = Some(format!(
                "journal persistence failed: {error}; retry retained journal"
            ));
        }
        Ok(journal.report(path))
    }

    fn trash_root(&self, create: bool) -> Result<PathBuf, SnapshotError> {
        let lexical_trash = self.sandbox.root().join(TRASH_DIR);
        if fs::symlink_metadata(&lexical_trash)
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return Err(SnapshotError::UnsafeSymlink(lexical_trash));
        }

        let trash_root = self.sandbox.resolve_for_write(&lexical_trash)?;
        if create {
            fs::create_dir_all(&trash_root)?;
        }
        if trash_root.exists() && !trash_root.is_dir() {
            return Err(SnapshotError::NotAFile(trash_root));
        }
        Ok(trash_root)
    }

    fn create_snapshot_dir(&self, trash_root: &Path) -> Result<(String, PathBuf), SnapshotError> {
        loop {
            let snapshot_id = Local::now().format("%Y%m%d_%H%M%S_%3f").to_string();
            let snapshot_dir = trash_root.join(&snapshot_id);
            match fs::create_dir(&snapshot_dir) {
                Ok(()) => return Ok((snapshot_id, snapshot_dir)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    // Snapshot ids have millisecond precision; wait for the next
                    // tick rather than replacing an existing snapshot.
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn latest_snapshot_id(&self, trash_root: &Path) -> Result<String, SnapshotError> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(trash_root)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if !file_type.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if valid_snapshot_id(&id) && entry.path().join(MANIFEST_FILE).is_file() {
                ids.push(id);
            }
        }
        ids.sort();
        ids.pop().ok_or(SnapshotError::NoSnapshots)
    }

    fn cleanup_old_snapshots(&self, trash_root: &Path) -> Result<(), SnapshotError> {
        let mut snapshots = Vec::new();
        let mut compensated = Vec::new();
        for entry in fs::read_dir(trash_root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if !valid_snapshot_id(&id) {
                continue;
            }
            if entry.path().join(MANIFEST_FILE).is_file() {
                snapshots.push((id, entry.path()));
            } else if entry.path().join(PATCH).is_file() {
                compensated.push((id, entry.path()));
            }
        }
        compensated.sort();
        let excess = compensated.len().saturating_sub(SNAPSHOT_RETENTION);
        for (id, dir) in compensated.into_iter().take(excess) {
            if self.read_journal(&dir.join(PATCH), &id)?.status == "compensated" {
                fs::remove_dir_all(dir)?;
            }
        }
        snapshots.sort_by(|left, right| left.0.cmp(&right.0));
        let excess = snapshots.len().saturating_sub(SNAPSHOT_RETENTION);
        for (id, old_snapshot) in snapshots.into_iter().take(excess) {
            let journal = old_snapshot.join(JOURNAL);
            if journal.try_exists()? && self.read_journal(&journal, &id)?.pending() {
                continue;
            }
            fs::remove_dir_all(old_snapshot)?;
        }
        Ok(())
    }

    fn reject_symlink_leaf(&self, path: &Path) -> Result<(), SnapshotError> {
        if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(SnapshotError::UnsafeSymlink(path.to_path_buf()));
        }
        Ok(())
    }

    fn restore_file_atomically(
        &self,
        source: &Path,
        target: &Path,
        transition: Option<(&Option<FileState>, &Option<FileState>)>,
    ) -> Result<(), SnapshotError> {
        let lexical_target = self
            .sandbox
            .root()
            .join(target.strip_prefix(self.sandbox.root()).unwrap_or(target));
        self.reject_symlink_leaf(&lexical_target)?;

        let safe_target = self.sandbox.resolve_for_write(target)?;
        let parent = safe_target
            .parent()
            .ok_or_else(|| SnapshotError::InvalidManifestPath(safe_target.clone()))?;
        fs::create_dir_all(parent)?;
        // Re-resolve after creating parent directories so a newly introduced
        // symlink cannot redirect the write outside the sandbox.
        let safe_target = self.sandbox.resolve_for_write(&safe_target)?;
        let parent = safe_target
            .parent()
            .ok_or_else(|| SnapshotError::InvalidManifestPath(safe_target.clone()))?;

        let mut temporary = NamedTempFile::new_in(parent)?;
        let backup = File::open(source)?;
        let metadata = backup.metadata()?;
        if !metadata.is_file() {
            return Err(SnapshotError::NotAFile(source.to_owned()));
        }
        let permissions = metadata.permissions();
        // The source can grow after preflight. Never publish a partial or
        // oversized temporary copy over the target.
        copy_bounded(backup, &mut temporary, MAX_FILE_BYTES)?;
        temporary.as_file().set_permissions(permissions)?;
        temporary.as_file().sync_all()?;
        if let Some((current, expected)) = transition {
            // The source and destination can both change during the bounded copy.
            if file_state(temporary.path())? != *expected {
                return Err(SnapshotError::Integrity(source.to_owned()));
            }
            if safe_target != target || file_state(&safe_target)? != *current {
                return Err(SnapshotError::Integrity(safe_target));
            }
        }
        if transition.is_some_and(|(current, _)| current.is_none()) {
            temporary.persist_noclobber(&safe_target)
        } else {
            temporary.persist(&safe_target)
        }
        .map_err(|error| error.error)?;
        sync_parent(&safe_target)?;
        Ok(())
    }
}

fn copy_bounded(source: impl Read, target: &mut impl Write, limit: u64) -> io::Result<()> {
    let copied = io::copy(&mut source.take(limit + 1), target)?;
    if copied > limit {
        return Err(io::Error::other("snapshot data exceeds byte budget"));
    }
    Ok(())
}

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, SnapshotError> {
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("snapshot data exceeds byte budget").into());
    }
    Ok(bytes)
}

fn file_state(path: &Path) -> Result<Option<FileState>, SnapshotError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(SnapshotError::NotAFile(path.to_owned()));
    }
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o7777)
    };
    #[cfg(not(unix))]
    let mode = None;
    Ok(Some(FileState {
        sha256: crate::read_output::sha256_hex(&read_bounded(path, MAX_FILE_BYTES)?),
        readonly: metadata.permissions().readonly(),
        mode,
    }))
}

fn atomic_json(path: &Path, bytes: &[u8]) -> Result<(), SnapshotError> {
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(io::Error::other("snapshot manifest exceeds byte budget").into());
    }
    let parent = path
        .parent()
        .ok_or_else(|| SnapshotError::InvalidManifestPath(path.to_owned()))?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    sync_parent(path)?;
    Ok(())
}

fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

// The ledger is written immediately before the manifest is published. A crash
// in between leaves a patch journal but no committed snapshot. A pruned or
// legacy snapshot has no such journal and its history remains valid.
pub(crate) fn unpublished_patch(root: &Path, id: &str) -> bool {
    if !valid_snapshot_id(id) {
        return false;
    }
    let dir = root.join(TRASH_DIR).join(id);
    dir.join(PATCH).is_file() && !dir.join(MANIFEST_FILE).is_file()
}

fn valid_snapshot_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 19
        && bytes[8] == b'_'
        && bytes[15] == b'_'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 8 || index == 15 || byte.is_ascii_digit())
}

fn validate_relative_path(path: &Path) -> Result<(), SnapshotError> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path.components().any(|component| {
            !matches!(component, Component::Normal(_))
                || component
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(TRASH_DIR)
        })
    {
        return Err(SnapshotError::InvalidManifestPath(path.to_path_buf()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tempfile::tempdir;

    use super::SnapshotManager;

    #[test]
    fn interrupted_patch_recovers_only_its_own_writes_and_preserves_latest() {
        for existed in [false, true] {
            for conflict in [false, true] {
                let temp = tempdir().unwrap();
                let root = temp.path().canonicalize().unwrap();
                let manager = SnapshotManager::new(&root).unwrap();
                let paths = [root.join("first"), root.join("second")];
                if existed {
                    fs::write(&paths[0], "old").unwrap();
                }
                let previous = manager.create_snapshot(&paths).unwrap();
                let mut staged: Vec<_> = paths
                    .iter()
                    .map(|_| {
                        let f = tempfile::Builder::new()
                            .prefix(".gemlatch-stage-")
                            .tempfile_in(&root)
                            .unwrap();
                        fs::write(f.path(), "patch").unwrap();
                        f
                    })
                    .collect();
                let mut txn = manager.begin_patch(&paths, &staged).unwrap();
                let id = txn.id().to_owned();
                txn.before_write(0).unwrap();
                staged.remove(0).persist(&paths[0]).unwrap();
                txn.before_write(1).unwrap();
                let (_, leftover) = staged.remove(0).keep().unwrap();
                drop(txn);
                if conflict {
                    fs::write(&paths[0], "external").unwrap();
                }
                let manager = SnapshotManager::new(&root).unwrap();
                assert_eq!(manager.most_recent_id().unwrap(), id);
                let report = manager.restore_snapshot_detailed(None).unwrap();
                assert!(!leftover.exists());
                assert_eq!(report.pending, conflict);
                if conflict {
                    assert_eq!(fs::read_to_string(&paths[0]).unwrap(), "external");
                    fs::write(&paths[0], "patch").unwrap();
                    assert!(!manager.restore_snapshot_detailed(None).unwrap().pending);
                }
                assert_eq!(paths[0].exists(), existed);
                if existed {
                    assert_eq!(fs::read_to_string(&paths[0]).unwrap(), "old");
                }
                assert_eq!(manager.most_recent_id().unwrap(), previous);
            }
        }
    }

    #[test]
    fn snapshot_copy_enforces_budget_while_reading() {
        let mut output = Vec::new();
        super::copy_bounded(&b"12345678"[..], &mut output, 8).unwrap();
        assert_eq!(output, b"12345678");
        output.clear();
        assert!(super::copy_bounded(std::io::repeat(0), &mut output, 8).is_err());
        assert_eq!(output.len(), 9);
    }

    #[test]
    fn oversized_snapshot_copy_preserves_existing_target() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("oversized");
        fs::File::create(&source)
            .unwrap()
            .set_len(super::MAX_FILE_BYTES + 1)
            .unwrap();
        let target = temp.path().join("target");
        fs::write(&target, b"retain").unwrap();
        let manager = SnapshotManager::new(temp.path()).unwrap();
        assert!(
            manager
                .restore_file_atomically(&source, &target, None)
                .is_err()
        );
        assert_eq!(fs::read(&target).unwrap(), b"retain");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[test]
    fn oversized_journal_preserves_previous_recovery_record() {
        let temp = tempdir().unwrap();
        let manager = SnapshotManager::new(temp.path()).unwrap();
        let path = temp.path().join("restore.json");
        let mut journal = super::RestoreJournal {
            version: 1,
            snapshot_id: "20260101_000000_000".into(),
            status: "prepared".into(),
            entries: Vec::new(),
            error: None,
        };
        manager.save_journal(&path, &journal).unwrap();
        let original = fs::read(&path).unwrap();
        journal.error = Some("x".repeat(super::MAX_MANIFEST_BYTES as usize));
        assert!(manager.save_journal(&path, &journal).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn creates_snapshot_and_restores_original_contents() {
        let temp = tempdir().unwrap();
        let file = temp.path().join("资料.txt");
        fs::write(&file, "原始内容").unwrap();
        let manager = SnapshotManager::new(temp.path()).unwrap();

        let snapshot_id = manager
            .create_snapshot(std::slice::from_ref(&PathBuf::from("资料.txt")))
            .unwrap();
        fs::write(&file, "修改后的内容").unwrap();
        manager.restore_snapshot(Some(&snapshot_id)).unwrap();

        assert_eq!(fs::read_to_string(file).unwrap(), "原始内容");
    }

    #[test]
    fn rollback_removes_files_that_did_not_exist_before_snapshot() {
        let temp = tempdir().unwrap();
        let manager = SnapshotManager::new(temp.path()).unwrap();
        let target = PathBuf::from("new.txt");
        manager
            .create_snapshot(std::slice::from_ref(&target))
            .unwrap();
        fs::write(temp.path().join(&target), "created later").unwrap();

        manager.restore_snapshot(None).unwrap();
        assert!(!temp.path().join(target).exists());
    }

    fn two_file_fixture() -> (tempfile::TempDir, SnapshotManager, String) {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a"), b"old-a").unwrap();
        fs::write(temp.path().join("b"), b"old-b").unwrap();
        let manager = SnapshotManager::new(temp.path()).unwrap();
        let id = manager.create_snapshot(&["a".into(), "b".into()]).unwrap();
        fs::write(temp.path().join("a"), b"new-a").unwrap();
        fs::write(temp.path().join("b"), b"new-b").unwrap();
        (temp, manager, id)
    }

    #[test]
    fn all_backups_are_verified_before_any_target_changes() {
        for corrupt in [false, true] {
            let (temp, manager, id) = two_file_fixture();
            let backup = temp.path().join(".mcp-trash").join(&id).join("content/b");
            if corrupt {
                fs::write(backup, b"corrupted").unwrap();
            } else {
                fs::remove_file(backup).unwrap();
            }
            assert!(manager.restore_snapshot(Some(&id)).is_err());
            assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"new-a");
            assert_eq!(fs::read(temp.path().join("b")).unwrap(), b"new-b");
            assert!(manager.pending_restores().unwrap().is_empty());
        }
    }

    #[test]
    fn second_target_preflight_permission_error_changes_nothing() {
        let (temp, manager, id) = two_file_fixture();
        let result = manager.restore_with_hook(Some(&id), &mut |phase, index| {
            if phase == "preflight" && index == 1 {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"new-a");
        assert_eq!(fs::read(temp.path().join("b")).unwrap(), b"new-b");
    }

    #[test]
    fn invalid_later_manifest_target_is_rejected_before_writes() {
        let (temp, manager, id) = two_file_fixture();
        let manifest = temp
            .path()
            .join(".mcp-trash")
            .join(&id)
            .join("manifest.json");
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        value["files"][1]["original_relative_path"] = serde_json::json!("../outside");
        fs::write(manifest, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(manager.restore_snapshot(Some(&id)).is_err());
        assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"new-a");
    }

    #[cfg(windows)]
    #[test]
    fn read_only_later_target_is_preflighted_on_windows() {
        let (temp, manager, id) = two_file_fixture();
        let target = temp.path().join("b");
        let original = fs::metadata(&target).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&target, readonly).unwrap();
        let result = manager.restore_snapshot(Some(&id));
        fs::set_permissions(&target, original).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"new-a");
        assert_eq!(fs::read(target).unwrap(), b"new-b");
    }

    #[test]
    fn compensation_recovers_deleted_new_files_and_removes_restored_deleted_files() {
        let temp = tempdir().unwrap();
        let manager = SnapshotManager::new(temp.path()).unwrap();
        fs::write(temp.path().join("deleted"), b"old").unwrap();
        fs::write(temp.path().join("last"), b"old-last").unwrap();
        let id = manager
            .create_snapshot(&["new".into(), "deleted".into(), "last".into()])
            .unwrap();
        fs::write(temp.path().join("new"), b"new\0binary").unwrap();
        fs::remove_file(temp.path().join("deleted")).unwrap();
        let report = manager
            .restore_with_hook(Some(&id), &mut |phase, index| {
                if phase == "replace" && index == 2 {
                    return Err(std::io::Error::other("replace failed"));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(report.status, "compensated");
        assert_eq!(fs::read(temp.path().join("new")).unwrap(), b"new\0binary");
        assert!(!temp.path().join("deleted").exists());
    }

    #[test]
    fn later_replace_failure_compensates_earlier_restore() {
        let (temp, manager, id) = two_file_fixture();
        let report = manager
            .restore_with_hook(Some(&id), &mut |phase, index| {
                if phase == "replace" && index == 1 {
                    return Err(std::io::Error::other("injected replace failure"));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(report.status, "compensated");
        assert!(!report.pending);
        assert_eq!(report.files[0].state, "compensated");
        assert_eq!(report.files[1].state, "compensated");
        assert!(
            report
                .files
                .iter()
                .all(|file| file.current_state == "before_restore")
        );
        assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"new-a");
        assert_eq!(fs::read(temp.path().join("b")).unwrap(), b"new-b");
    }

    #[test]
    fn failed_compensation_is_reported_and_restart_can_retry() {
        let (temp, manager, id) = two_file_fixture();
        let report = manager
            .restore_with_hook(Some(&id), &mut |phase, index| {
                if (phase == "restore" && index == 1) || phase == "compensate" {
                    return Err(std::io::Error::other("injected failure"));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(report.status, "blocked");
        assert_eq!(report.files[0].current_state, "snapshot");
        assert_eq!(report.files[1].current_state, "before_restore");
        assert!(report.pending);
        assert!(manager.create_snapshot(&["a".into()]).is_err());
        let restarted = SnapshotManager::new(temp.path()).unwrap();
        assert_eq!(restarted.pending_restores().unwrap().len(), 1);
        let compensated = restarted.restore_snapshot_detailed(Some(&id)).unwrap();
        assert_eq!(compensated.status, "compensated");
        assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"new-a");
        assert!(restarted.pending_restores().unwrap().is_empty());
        restarted.restore_snapshot(Some(&id)).unwrap();
        assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"old-a");
        assert_eq!(fs::read(temp.path().join("b")).unwrap(), b"old-b");
    }

    #[test]
    fn interruption_journal_recovers_and_does_not_overwrite_external_edits() {
        for conflict in [false, true] {
            let (temp, manager, id) = two_file_fixture();
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = manager.restore_with_hook(Some(&id), &mut |phase, index| {
                    assert!(
                        !(phase == "restore" && index == 1),
                        "simulated process interruption"
                    );
                    Ok(())
                });
            }));
            assert!(panic.is_err());
            if conflict {
                fs::write(temp.path().join("a"), b"external edit").unwrap();
            }
            let restarted = SnapshotManager::new(temp.path()).unwrap();
            assert_eq!(restarted.pending_restores().unwrap().len(), 1);
            let report = restarted.restore_snapshot_detailed(Some(&id)).unwrap();
            if conflict {
                assert_eq!(report.status, "blocked");
                assert_eq!(report.files[0].current_state, "conflict");
                assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"external edit");
            } else {
                assert_eq!(report.status, "compensated");
                assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"new-a");
            }
        }
    }

    #[test]
    fn interrupted_restore_pins_snapshot_against_retention() {
        let (temp, manager, id) = two_file_fixture();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = manager.restore_with_hook(Some(&id), &mut |phase, index| {
                assert!(!(phase == "restore" && index == 1), "interruption");
                Ok(())
            });
        }));
        let trash = manager.trash_root(false).unwrap();
        for index in 0..25 {
            let dir = trash.join(format!("99991231_235959_{index:03}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("manifest.json"), br#"{"files":[]}"#).unwrap();
        }
        manager.cleanup_old_snapshots(&trash).unwrap();
        assert!(
            temp.path()
                .join(".mcp-trash")
                .join(&id)
                .join("compensation/0")
                .exists()
        );
        manager.restore_snapshot_detailed(Some(&id)).unwrap();
        assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"new-a");
    }

    #[test]
    fn legacy_manifest_without_hash_remains_readable() {
        let (temp, manager, id) = two_file_fixture();
        let manifest = temp
            .path()
            .join(".mcp-trash")
            .join(&id)
            .join("manifest.json");
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        for file in value["files"].as_array_mut().unwrap() {
            file.as_object_mut().unwrap().remove("sha256");
        }
        fs::write(manifest, serde_json::to_vec(&value).unwrap()).unwrap();
        manager.restore_snapshot(Some(&id)).unwrap();
        assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"old-a");
    }

    #[test]
    fn restore_crash_child() {
        let Ok(root) = std::env::var("GEMLATCH_RESTORE_CRASH_ROOT") else {
            return;
        };
        let id = std::env::var("GEMLATCH_RESTORE_CRASH_ID").unwrap();
        let manager = SnapshotManager::new(root).unwrap();
        let _ = manager.restore_with_hook(Some(&id), &mut |phase, index| {
            if phase == "after_replace" && index == 0 {
                std::process::exit(73);
            }
            Ok(())
        });
        panic!("crash injection was not reached");
    }

    #[test]
    fn terminated_process_leaves_durable_retryable_record() {
        let (temp, manager, id) = two_file_fixture();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "snapshot::tests::restore_crash_child",
                "--nocapture",
            ])
            .env("GEMLATCH_RESTORE_CRASH_ROOT", temp.path())
            .env("GEMLATCH_RESTORE_CRASH_ID", &id)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73));
        assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"old-a");
        assert_eq!(manager.pending_restores().unwrap().len(), 1);
        let report = manager.restore_snapshot_detailed(Some(&id)).unwrap();
        assert_eq!(report.status, "compensated");
        assert_eq!(fs::read(temp.path().join("a")).unwrap(), b"new-a");
        assert_eq!(fs::read(temp.path().join("b")).unwrap(), b"new-b");
    }

    #[cfg(unix)]
    #[test]
    fn rollback_restores_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().unwrap();
        let file = temp.path().join("script.sh");
        fs::write(&file, "#!/bin/sh\necho v1\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();

        let manager = SnapshotManager::new(temp.path()).unwrap();
        let snapshot_id = manager
            .create_snapshot(std::slice::from_ref(&PathBuf::from("script.sh")))
            .unwrap();

        fs::write(&file, "#!/bin/sh\necho v2\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        manager.restore_snapshot(Some(&snapshot_id)).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "#!/bin/sh\necho v1\n");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
}
