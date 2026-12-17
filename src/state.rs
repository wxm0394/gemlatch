use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::clock::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::guard::truncate_utf8;
use crate::redact::{Redactor, TextKind};
use crate::sandbox::{SandboxError, SandboxPath};

const STATE_PATH: &str = ".mcp-trash/state.json";
pub(crate) const RECENT_LIMIT: usize = 10;

#[derive(Debug, Error)]
pub enum LedgerError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("ledger storage must not be a symbolic link: {0}")]
    UnsafeStorage(PathBuf),
    #[error("ledger edit path must be workspace-relative: {0}")]
    InvalidPath(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EditRecord {
    pub path: String,
    pub timestamp: String,
    pub snapshot_id: String,
    pub diff: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Fail,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckRecord {
    pub status: CheckStatus,
    pub timestamp: String,
    pub summary: String,
    #[serde(default)]
    pub stale: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerificationRecord {
    pub preset: String,
    pub result: CheckRecord,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RollbackRecord {
    pub snapshot_id: String,
    pub timestamp: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandRecord {
    pub command: String,
    pub subpath: String,
    pub shell: String,
    pub timestamp: String,
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LedgerData {
    /// Oldest first. This is history, not a claim about the current file contents.
    pub recent_edits: Vec<EditRecord>,
    pub last_check: Option<CheckRecord>,
    pub last_verification: Option<VerificationRecord>,
    pub last_rollback: Option<RollbackRecord>,
    pub recent_commands: Vec<CommandRecord>,
}

/// One instance per workspace, serialized by AgentTools' operation lock.
/// Both the on-disk file and in-memory state advance only after atomic persist.
#[derive(Debug)]
pub struct WorkspaceLedger {
    sandbox: SandboxPath,
    data: LedgerData,
    redactor: Arc<Redactor>,
}

impl WorkspaceLedger {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, LedgerError> {
        let mut ledger = Self {
            sandbox: SandboxPath::new(root)?,
            data: LedgerData::default(),
            redactor: Arc::new(Redactor::default()),
        };
        let path = ledger.storage_path()?;
        match fs::read(path) {
            Ok(bytes) => {
                ledger.data = serde_json::from_slice(&bytes)?;
                let root = ledger.sandbox.root();
                ledger
                    .data
                    .recent_edits
                    .retain(|edit| !crate::snapshot::unpublished_patch(root, &edit.snapshot_id));
                let excess = ledger.data.recent_edits.len().saturating_sub(RECENT_LIMIT);
                ledger.data.recent_edits.drain(..excess);
                let excess = ledger
                    .data
                    .recent_commands
                    .len()
                    .saturating_sub(RECENT_LIMIT);
                ledger.data.recent_commands.drain(..excess);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(ledger)
    }

    pub fn with_unrestricted(mut self, enabled: bool) -> Self {
        self.sandbox = self.sandbox.with_unrestricted(enabled);
        self
    }

    pub fn with_protected_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.sandbox = self.sandbox.with_protected_paths(paths);
        self
    }

    pub fn data(&self) -> &LedgerData {
        &self.data
    }

    pub fn with_redactor(mut self, redactor: Arc<Redactor>) -> Self {
        self.set_redactor(redactor);
        self
    }

    pub fn set_redactor(&mut self, redactor: Arc<Redactor>) {
        self.redactor = redactor;
        if let Ok(mut value) = serde_json::to_value(&self.data) {
            self.redactor.redact_value(&mut value);
            if let Ok(data) = serde_json::from_value(value) {
                self.data = data;
            }
        }
    }

    pub fn record_edit(
        &mut self,
        path: &str,
        snapshot_id: &str,
        diff: &str,
    ) -> Result<(), LedgerError> {
        self.record_edits(&[(path.to_owned(), diff.to_owned())], snapshot_id)
    }

    /// Persist an entire patch's history in a single replacement of state.json.
    pub fn record_edits(
        &mut self,
        edits: &[(String, String)],
        snapshot_id: &str,
    ) -> Result<(), LedgerError> {
        let mut next = self.data.clone();
        for (path, _) in edits {
            let relative = Path::new(path);
            let invalid = if self.sandbox.is_unrestricted() {
                relative.as_os_str().is_empty()
                    || relative.components().any(|part| {
                        matches!(part, std::path::Component::ParentDir)
                            || part
                                .as_os_str()
                                .to_string_lossy()
                                .eq_ignore_ascii_case(".mcp-trash")
                    })
            } else {
                relative.as_os_str().is_empty()
                    || relative.is_absolute()
                    || relative.components().any(|part| {
                        !matches!(part, std::path::Component::Normal(_))
                            || part
                                .as_os_str()
                                .to_string_lossy()
                                .eq_ignore_ascii_case(".mcp-trash")
                    })
            };
            if invalid {
                return Err(LedgerError::InvalidPath(path.clone()));
            }
        }
        for (path, diff) in &edits[edits.len().saturating_sub(RECENT_LIMIT)..] {
            next.recent_edits.push(EditRecord {
                path: path.clone(),
                timestamp: now(),
                snapshot_id: snapshot_id.to_owned(),
                diff: truncate_utf8(
                    &self.redactor.redact_diff(diff).0,
                    32768,
                    "\n[diff truncated]",
                ),
            });
        }
        let excess = next.recent_edits.len().saturating_sub(RECENT_LIMIT);
        next.recent_edits.drain(..excess);
        if let Some(check) = &mut next.last_check {
            check.stale = true;
        }
        if let Some(verification) = &mut next.last_verification {
            verification.result.stale = true;
        }
        self.commit(next)
    }

    pub fn record_check(&mut self, passed: bool, output: &str) -> Result<(), LedgerError> {
        let mut next = self.data.clone();
        next.last_check = Some(CheckRecord {
            status: if passed {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            },
            timestamp: now(),
            summary: if passed {
                String::new()
            } else {
                self.redactor
                    .redact(TextKind::Output, output)
                    .chars()
                    .take(500)
                    .collect()
            },
            stale: false,
        });
        self.commit(next)
    }

    /// A custom read-only preset must never masquerade as a cargo_check result.
    pub fn record_verification(
        &mut self,
        preset: &str,
        passed: bool,
        output: &str,
    ) -> Result<(), LedgerError> {
        if preset == "cargo_check" {
            return self.record_check(passed, output);
        }
        let mut next = self.data.clone();
        next.last_verification = Some(VerificationRecord {
            preset: preset.to_owned(),
            result: CheckRecord {
                status: if passed {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Fail
                },
                timestamp: now(),
                summary: if passed {
                    String::new()
                } else {
                    self.redactor
                        .redact(TextKind::Output, output)
                        .chars()
                        .take(500)
                        .collect()
                },
                stale: false,
            },
        });
        self.commit(next)
    }

    pub fn record_rollback(&mut self, snapshot_id: &str) -> Result<(), LedgerError> {
        let mut next = self.data.clone();
        next.last_rollback = Some(RollbackRecord {
            snapshot_id: snapshot_id.to_owned(),
            timestamp: now(),
        });
        if let Some(check) = &mut next.last_check {
            check.stale = true;
        }
        if let Some(verification) = &mut next.last_verification {
            verification.result.stale = true;
        }
        self.commit(next)
    }

    pub fn record_command(&mut self, mut command: CommandRecord) -> Result<(), LedgerError> {
        let mut next = self.data.clone();
        command.timestamp = now();
        next.recent_commands.push(command);
        let excess = next.recent_commands.len().saturating_sub(RECENT_LIMIT);
        next.recent_commands.drain(..excess);
        // An unrestricted shell may mutate the workspace even when it fails.
        if let Some(check) = &mut next.last_check {
            check.stale = true;
        }
        if let Some(verification) = &mut next.last_verification {
            verification.result.stale = true;
        }
        self.commit(next)
    }

    pub fn render_summary(&self) -> String {
        let mut text = String::from("[WORKSPACE LEDGER]\n");
        if let Some(last) = self.data.recent_edits.last() {
            text.push_str(&format!("last_snapshot: {}\n", last.snapshot_id));
        }
        match &self.data.last_check {
            Some(check) => {
                let status = if check.status == CheckStatus::Pass {
                    "pass"
                } else {
                    "fail"
                };
                text.push_str(&format!(
                    "last_check: {status} @ {}{}\n",
                    check.timestamp,
                    if check.stale {
                        " [stale: workspace changed]"
                    } else {
                        ""
                    }
                ));
                if !check.summary.is_empty() {
                    text.push_str(&truncate_utf8(
                        &check.summary.replace(['\n', '\r'], " "),
                        180,
                        "…",
                    ));
                    text.push('\n');
                }
            }
            None => text.push_str("last_check: none\n"),
        }
        if let Some(verification) = &self.data.last_verification {
            let status = if verification.result.status == CheckStatus::Pass {
                "pass"
            } else {
                "fail"
            };
            text.push_str(&format!(
                "last_verify: {} {status} @ {}{}\n",
                truncate_utf8(&verification.preset, 60, "…"),
                verification.result.timestamp,
                if verification.result.stale {
                    " [stale]"
                } else {
                    ""
                }
            ));
        }
        if let Some(rollback) = &self.data.last_rollback {
            text.push_str(&format!(
                "last_rollback: {} @ {}\n",
                rollback.snapshot_id, rollback.timestamp
            ));
        }
        if let Some(command) = self.data.recent_commands.last() {
            text.push_str(&format!(
                "last_shell: {} | {} ms | exit={:?} | timed_out={}\n",
                truncate_utf8(&command.command.replace(['\n', '\r'], " "), 100, "…"),
                command.duration_ms,
                command.exit_code,
                command.timed_out
            ));
        }
        text.push_str("recent_edits (newest first):\n");
        if self.data.recent_edits.is_empty() {
            text.push_str("(none)\n");
        }
        for edit in self.data.recent_edits.iter().rev() {
            text.push_str(&format!(
                "{} | {} | {}\n",
                truncate_utf8(&edit.path.replace(['\n', '\r'], " "), 100, "…"),
                edit.timestamp,
                edit.snapshot_id,
            ));
        }
        truncate_utf8(&text, 1024, "\n[ledger summary truncated]")
    }

    fn storage_path(&self) -> Result<PathBuf, LedgerError> {
        for path in [
            self.sandbox.root().join(".mcp-trash"),
            self.sandbox.root().join(STATE_PATH),
        ] {
            if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return Err(LedgerError::UnsafeStorage(path));
            }
        }
        Ok(self.sandbox.resolve_for_write(STATE_PATH)?)
    }

    pub(crate) fn commit(&mut self, next: LedgerData) -> Result<(), LedgerError> {
        let path = self.storage_path()?;
        let parent = path.parent().expect("state path has a parent");
        fs::create_dir_all(parent)?;
        let path = self.storage_path()?;
        let mut temporary = NamedTempFile::new_in(path.parent().expect("state parent"))?;
        let mut value = serde_json::to_value(&next)?;
        self.redactor.redact_value(&mut value);
        temporary.write_all(&serde_json::to_vec_pretty(&value)?)?;
        temporary.as_file().sync_all()?;
        // Check storage again immediately before replacing it.
        if self.storage_path()? != path {
            return Err(LedgerError::UnsafeStorage(path));
        }
        temporary.persist(&path).map_err(|error| error.error)?;
        self.data = next;
        Ok(())
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn persists_rotates_and_renders_bounded_utf8_summary() {
        let temp = tempdir().unwrap();
        let mut ledger = WorkspaceLedger::load(temp.path()).unwrap();
        assert!(!temp.path().join(STATE_PATH).exists());
        for index in 0..12 {
            ledger
                .record_edit(
                    &format!("资料/{index}.rs"),
                    "20261130_120000_001",
                    "-old\n+new",
                )
                .unwrap();
        }
        ledger.record_check(false, &"中文报错".repeat(200)).unwrap();
        let ledger = WorkspaceLedger::load(temp.path()).unwrap();
        assert_eq!(ledger.data().recent_edits.len(), 10);
        assert_eq!(ledger.data().recent_edits[0].path, "资料/2.rs");
        assert_eq!(ledger.data().recent_edits[9].diff, "-old\n+new");
        assert_eq!(
            ledger
                .data()
                .last_check
                .as_ref()
                .unwrap()
                .summary
                .chars()
                .count(),
            500
        );
        let summary = ledger.render_summary();
        assert!(summary.len() <= 1024);
        assert!(summary.contains("last_check: fail"));
        assert!(summary.contains("资料/11.rs"));
    }

    #[test]
    fn restart_omits_unpublished_patch_but_keeps_older_history() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let mut ledger = WorkspaceLedger::load(root).unwrap();
        let previous = "20261214_093000_100";
        let pending = "20261214_093001_100";
        ledger.record_edit("first.txt", previous, "first").unwrap();
        ledger.record_edit("second.txt", pending, "second").unwrap();
        let dir = root.join(".mcp-trash").join(pending);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("patch.json"), "{}").unwrap();
        let loaded = WorkspaceLedger::load(root).unwrap();
        assert_eq!(loaded.data().recent_edits.len(), 1);
        assert_eq!(loaded.data().recent_edits[0].snapshot_id, previous);
        fs::write(dir.join("manifest.json"), "{}").unwrap();
        let published = WorkspaceLedger::load(root).unwrap();
        assert_eq!(published.data().recent_edits.len(), 2);
    }

    #[test]
    fn rollback_and_edits_invalidate_old_check_without_erasing_history() {
        let temp = tempdir().unwrap();
        let mut ledger = WorkspaceLedger::load(temp.path()).unwrap();
        ledger.record_check(true, "ok").unwrap();
        ledger.record_edit("main.rs", "id", "diff").unwrap();
        assert!(ledger.data().last_check.as_ref().unwrap().stale);
        ledger.record_check(true, "ok").unwrap();
        ledger.record_rollback("id").unwrap();
        let ledger = WorkspaceLedger::load(temp.path()).unwrap();
        assert!(ledger.render_summary().contains("last_rollback: id"));
        assert!(ledger.data().last_check.as_ref().unwrap().stale);
        assert_eq!(ledger.data().recent_edits.len(), 1);
    }

    #[test]
    fn corrupt_state_is_not_silently_overwritten() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".mcp-trash")).unwrap();
        fs::write(temp.path().join(STATE_PATH), "not-json").unwrap();
        assert!(WorkspaceLedger::load(temp.path()).is_err());
        assert_eq!(
            fs::read_to_string(temp.path().join(STATE_PATH)).unwrap(),
            "not-json"
        );
    }

    #[test]
    fn failed_persist_does_not_advance_memory() {
        let temp = tempdir().unwrap();
        let mut ledger = WorkspaceLedger::load(temp.path()).unwrap();
        fs::create_dir_all(temp.path().join(STATE_PATH)).unwrap();
        assert!(ledger.record_edit("main.rs", "id", "diff").is_err());
        assert!(ledger.data().recent_edits.is_empty());
    }
}
