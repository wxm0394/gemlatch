use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{TaskStatus, TaskTemplate};

use super::{DelegateOptions, DelegateReport};

const CACHE_REL_DIR: &str = ".mcp-trash/cache";
const STALE_LOCK_AGE_SECS: u64 = 30;
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(40);

pub fn parse_cache_ttl_sec(cli: Option<u64>, no_cache: bool, env_val: Option<&str>) -> u64 {
    if no_cache {
        return 0;
    }
    cli.or_else(|| env_val.and_then(|v| v.trim().parse::<u64>().ok()))
        .unwrap_or(0)
}

pub(super) fn is_cacheable(opts: &DelegateOptions) -> bool {
    opts.cache_ttl_sec > 0
        && !opts.continue_chat
        && matches!(
            opts.template,
            Some(TaskTemplate::Recon | TaskTemplate::Review)
        )
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn git_fingerprint(workspace_root: &Path) -> String {
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(workspace_root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|| "no-git".to_owned());

    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(workspace_root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    let mut hasher = Sha256::new();
    hasher.update(head.as_bytes());
    hasher.update(b"\0");
    hasher.update(status.as_bytes());
    hex_digest(&hasher.finalize())
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(super) fn compute_cache_key(workspace_root: &Path, opts: &DelegateOptions) -> String {
    let canonical = fs::canonicalize(workspace_root)
        .map(strip_verbatim_prefix)
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let repo_fp = git_fingerprint(&canonical);

    let mut hasher = Sha256::new();
    hasher.update(b"gemlatch-cache-v1\0");
    hasher.update(canonical.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(repo_fp.as_bytes());
    hasher.update(b"\0");
    hasher.update(format!("{:?}", opts.template).as_bytes());
    hasher.update(b"\0");
    hasher.update(opts.prompt.as_bytes());
    for item in &opts.constraints {
        hasher.update(b"\0c:");
        hasher.update(item.as_bytes());
    }
    for item in &opts.context_files {
        hasher.update(b"\0f:");
        hasher.update(item.as_bytes());
    }
    for item in &opts.attachments {
        hasher.update(b"\0a:");
        hasher.update(item.as_bytes());
    }
    hex_digest(&hasher.finalize())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedReportEntry {
    cached_at_unix: u64,
    report: DelegateReport,
}

fn cache_file_path(workspace_root: &Path, key: &str) -> PathBuf {
    workspace_root
        .join(CACHE_REL_DIR)
        .join(format!("{key}.json"))
}

pub(super) fn load_cached_report(
    workspace_root: &Path,
    key: &str,
    ttl_sec: u64,
) -> Option<DelegateReport> {
    if ttl_sec == 0 {
        return None;
    }
    let path = cache_file_path(workspace_root, key);
    let raw = fs::read_to_string(&path).ok()?;
    let entry: CachedReportEntry = serde_json::from_str(&raw).ok()?;
    if now_unix_secs().saturating_sub(entry.cached_at_unix) > ttl_sec {
        return None;
    }
    let mut report = entry.report;
    report.duration_ms = 0;
    report.mcp_tool_calls = 0;
    Some(report)
}

pub(super) fn store_cached_report(workspace_root: &Path, key: &str, report: &DelegateReport) {
    if report.status != TaskStatus::Completed || !report.changed_files.is_empty() {
        return;
    }
    let dir = workspace_root.join(CACHE_REL_DIR);
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let entry = CachedReportEntry {
        cached_at_unix: now_unix_secs(),
        report: report.clone(),
    };
    let Ok(bytes) = serde_json::to_vec_pretty(&entry) else {
        return;
    };
    let Ok(mut tmp) = NamedTempFile::new_in(&dir) else {
        return;
    };
    if tmp.write_all(&bytes).is_err() {
        return;
    }
    let _ = tmp.persist(cache_file_path(workspace_root, key));
}

/// Cross-process lockfile serializing the short preflight window (`POST /local/workspace` +
/// `POST /local/tasks`) across concurrent multi-repo CLI invocations sharing one gateway port.
pub(super) struct PreflightLock {
    path: PathBuf,
}

impl PreflightLock {
    pub(super) async fn acquire(port: u16, timeout: Duration) -> Option<Self> {
        let path = std::env::temp_dir().join(format!("gemlatch-preflight-{port}.lock"));
        Self::acquire_at(path, timeout, Duration::from_secs(STALE_LOCK_AGE_SECS)).await
    }

    async fn acquire_at(path: PathBuf, timeout: Duration, stale_age: Duration) -> Option<Self> {
        let deadline = Instant::now() + timeout;
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let _ = writeln!(file, "pid={} ts={}", std::process::id(), now_unix_secs());
                    return Some(Self { path });
                }
                Err(_) => {
                    if let Ok(meta) = fs::metadata(&path)
                        && let Ok(modified) = meta.modified()
                        && modified.elapsed().unwrap_or_default() >= stale_age
                    {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return None;
                    }
                    tokio::time::sleep(LOCK_RETRY_INTERVAL).await;
                }
            }
        }
    }
}

impl Drop for PreflightLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegate::{DEFAULT_WAIT_IF_BUSY_SEC, EXIT_COMPLETED, OutputFormat};

    fn sample_opts(prompt: &str) -> DelegateOptions {
        DelegateOptions {
            prompt: prompt.into(),
            constraints: vec![],
            acceptance_criteria: vec![],
            acceptance_commands: vec![],
            acceptance_cwd: None,
            acceptance_timeout_sec: 180,
            max_acceptance_retries: 0,
            template: Some(TaskTemplate::Recon),
            context_files: vec![],
            attachments: vec![],
            attach_any: false,
            review_feedback: None,
            port: 3006,
            cdp_port: 9222,
            mention: None,
            ui_mode: None,
            web_model_candidates: vec![],
            continue_chat: false,
            force: false,
            wait_if_busy_sec: DEFAULT_WAIT_IF_BUSY_SEC,
            timeout_sec: 120,
            wait_for_approval: false,
            approval_timeout_sec: 180,
            cache_ttl_sec: 3600,
            nudge_once: true,
            allow_text_sentinel: false,
            format: OutputFormat::Json,
            selectors_path: None,
            workspace: None,
            report_path: None,
            max_stdout_bytes: 3072,
            cross_review: false,
            review_model_candidates: vec![],
            review_timeout_sec: 300,
            fail_on_review_blocker: false,
            persist_session: true,
            batch_id: None,
            batch_index: None,
            allowed_write_globs: vec![],
            forbidden_paths: vec![],
            managed: None,
            detach: false,
            lease_owner: None,
        }
    }

    fn sample_report(summary: &str) -> DelegateReport {
        DelegateReport {
            task_id: "task_cache_test".into(),
            status: TaskStatus::Completed,
            exit_code: EXIT_COMPLETED,
            exit_reason: "completed".into(),
            duration_ms: 12345,
            mcp_tool_calls: 4,
            chat_url: None,
            ui_mode: None,
            web_model: Some("Neon".into()),
            report_path: None,
            acceptance_attempts: 0,
            last_acceptance_output: None,
            summary: summary.into(),
            changed_files: vec![],
            git_diff_stat: String::new(),
            questions: vec![],
            blockers: vec![],
            action_required: None,
            web_reply_excerpt: None,
            review: None,
            isolation_branch: None,
            isolation_commit: None,
            patch_path: None,
            worktree_kept_at: None,
        }
    }

    #[test]
    fn parse_cache_ttl_sec_respects_flags_and_env() {
        assert_eq!(parse_cache_ttl_sec(None, false, None), 0);
        assert_eq!(parse_cache_ttl_sec(None, false, Some("3600")), 3600);
        assert_eq!(parse_cache_ttl_sec(Some(600), false, Some("3600")), 600);
        assert_eq!(parse_cache_ttl_sec(Some(600), true, Some("3600")), 0);
        assert_eq!(parse_cache_ttl_sec(None, false, Some("invalid")), 0);
    }

    #[test]
    fn cache_store_load_and_key_separation() {
        let dir = tempfile::tempdir().unwrap();
        let opts_a = sample_opts("Inspect module A");
        let opts_b = sample_opts("Inspect module B");
        let key_a = compute_cache_key(dir.path(), &opts_a);
        let key_b = compute_cache_key(dir.path(), &opts_b);
        assert_ne!(key_a, key_b);

        store_cached_report(dir.path(), &key_a, &sample_report("Module A OK"));
        let hit = load_cached_report(dir.path(), &key_a, 3600).expect("cache hit");
        assert_eq!(hit.summary, "Module A OK");
        assert_eq!(hit.duration_ms, 0);
        assert_eq!(hit.mcp_tool_calls, 0);
        assert!(load_cached_report(dir.path(), &key_b, 3600).is_none());
        assert!(load_cached_report(dir.path(), &key_a, 0).is_none());
    }

    #[tokio::test]
    async fn preflight_lock_blocks_second_holder_and_reaps_stale() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("preflight-test.lock");

        let guard = PreflightLock::acquire_at(
            lock_path.clone(),
            Duration::from_millis(200),
            Duration::from_secs(30),
        )
        .await
        .expect("first acquire");

        let blocked = PreflightLock::acquire_at(
            lock_path.clone(),
            Duration::from_millis(100),
            Duration::from_secs(30),
        )
        .await;
        assert!(blocked.is_none(), "second holder should wait/timeout");

        drop(guard);
        assert!(!lock_path.exists(), "Drop should remove lockfile");

        // Stale lock recovery (stale_age = 0ms)
        fs::write(&lock_path, "pid=999999 ts=0\n").unwrap();
        let recovered = PreflightLock::acquire_at(
            lock_path.clone(),
            Duration::from_millis(200),
            Duration::from_millis(0),
        )
        .await;
        assert!(recovered.is_some(), "stale lock should be reaped");
    }
}
