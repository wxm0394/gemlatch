use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, Instant};

use crate::clock::Utc;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::guard::truncate_utf8;
use crate::local_http::{LocalHttpError, get_json, post_json};
use crate::metrics::{BatchMetrics, TaskMetrics};
use crate::runtime_state::{
    BATCH_CHECKPOINT_SCHEMA_VERSION, BatchCheckpoint, BatchCheckpointItem, ManagedTaskRequest,
    WorkspaceLock, new_managed_id, process_identity, unix_now, validate_batch_id,
};
use crate::sandbox::{SandboxPath, strip_verbatim_prefix};
use crate::task_bus::{McpHeartbeat, TaskTemplate};
use crate::write_fence::WriteFence;

use super::{DelegateBackend, TaskReasoning};
use super::report::DelegateReport;
use super::session::{TaskEnvelope, classify_http_error};
use super::watchdog::execute_delegate_internal;
use super::worker::run_managed_foreground;
use super::{
    DelegateError, DelegateErrorKind, EXIT_CANCELLED, EXIT_CDP_UNAVAILABLE, EXIT_COMPLETED,
    EXIT_COMPLETED_UNREPORTED, EXIT_FAILED, EXIT_GATE_MISMATCH, EXIT_GATEWAY_UNREACHABLE,
    EXIT_LOCAL_ERROR, EXIT_NEEDS_HUMAN, EXIT_NEEDS_INPUT, EXIT_RATE_LIMITED, EXIT_REVIEW_REJECTED,
    EXIT_TIMED_OUT, EXIT_WORKSPACE_CONFLICT, OutputFormat, emit_error_json, exit_reason_for_code,
    parse_web_model_candidates,
};

pub const DEFAULT_MAX_PARALLEL: usize = 1;
pub const MAX_PARALLEL_LIMIT: usize = crate::task_bus::MAX_CONCURRENT_TASKS;

const BATCH_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
struct BatchHealthResponse {
    #[serde(default)]
    delegate: Option<bool>,
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    legacy_lease_active: Option<bool>,
}

/// Bounded local concurrent future set (up to `MAX_PARALLEL_LIMIT` workers). Avoids `Send` bounds
/// on inner `execute_delegate_internal` / `run_managed_foreground` futures
/// while running all active workers concurrently on the Tokio reactor.
struct LocalJoinSet<T> {
    futs: Vec<Pin<Box<dyn Future<Output = T>>>>,
}

impl<T> LocalJoinSet<T> {
    fn new() -> Self {
        Self { futs: Vec::new() }
    }

    fn len(&self) -> usize {
        self.futs.len()
    }

    fn is_empty(&self) -> bool {
        self.futs.is_empty()
    }

    fn spawn<F>(&mut self, fut: F)
    where
        F: Future<Output = T> + 'static,
    {
        self.futs.push(Box::pin(fut));
    }

    async fn join_next(&mut self) -> Option<T> {
        if self.futs.is_empty() {
            return None;
        }
        std::future::poll_fn(|cx| {
            for idx in 0..self.futs.len() {
                if let Poll::Ready(val) = self.futs[idx].as_mut().poll(cx) {
                    drop(self.futs.swap_remove(idx));
                    return Poll::Ready(Some(val));
                }
            }
            Poll::Pending
        })
        .await
    }
}

fn default_one() -> usize {
    1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskAccess {
    ReadOnly,
    Write,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BatchDefaults {
    pub workspace: Option<PathBuf>,
    pub ui_mode: Option<String>,
    pub task_reasoning: Option<TaskReasoning>,
    pub web_model: Option<StringOrVec>,
    pub mention: Option<String>,
    pub timeout_sec: Option<u64>,
    pub approval_timeout_sec: Option<u64>,
    pub acceptance_timeout_sec: Option<u64>,
    pub max_acceptance_retries: Option<u32>,
    pub cross_review: Option<bool>,
    pub review_model: Option<StringOrVec>,
    pub review_timeout_sec: Option<u64>,
    pub fail_on_review_blocker: Option<bool>,
    #[serde(default)]
    pub attach_any: Option<bool>,
    #[serde(default)]
    pub isolate: Option<bool>,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub export_patch_only: Option<bool>,
    #[serde(default)]
    pub share_cargo_target: Option<bool>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub backend: Option<DelegateBackend>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub api_model: Option<String>,
    #[serde(default)]
    pub escalate_model: Option<String>,
    #[serde(default)]
    pub max_turns: Option<usize>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BatchTaskItem {
    pub id: Option<String>,
    pub prompt: Option<String>,
    pub task_file: Option<PathBuf>,
    pub template: Option<TaskTemplate>,
    pub mode: Option<String>,
    pub workspace: Option<PathBuf>,
    #[serde(default, alias = "constraints")]
    pub constraint: Vec<String>,
    #[serde(default, alias = "acceptance_commands")]
    pub acceptance: Vec<String>,
    #[serde(default, alias = "acceptance_criteria")]
    pub acceptance_note: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: Option<u64>,
    pub max_acceptance_retries: Option<u32>,
    pub timeout_sec: Option<u64>,
    pub web_model: Option<StringOrVec>,
    pub ui_mode: Option<String>,
    pub task_reasoning: Option<TaskReasoning>,
    pub cross_review: Option<bool>,
    pub fail_on_review_blocker: Option<bool>,
    pub continue_on_error: Option<bool>,
    #[serde(default, alias = "attachments")]
    pub attach: Vec<String>,
    #[serde(default)]
    pub attach_any: Option<bool>,
    #[serde(default)]
    pub access: Option<TaskAccess>,
    #[serde(default)]
    pub isolate: Option<bool>,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub export_patch_only: Option<bool>,
    #[serde(default)]
    pub share_cargo_target: Option<bool>,
    #[serde(default, alias = "allowed_write_globs")]
    pub allow_write: Vec<String>,
    #[serde(default, alias = "forbidden_paths")]
    pub forbid_write: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub exclusive_group: Option<String>,
    #[serde(default)]
    pub context_files: Option<Vec<String>>,
    #[serde(default)]
    pub backend: Option<DelegateBackend>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub api_model: Option<String>,
    #[serde(default)]
    pub escalate_model: Option<String>,
    #[serde(default)]
    pub max_turns: Option<usize>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BatchManifest {
    pub batch_id: Option<String>,
    pub stop_on_error: Option<bool>,
    #[serde(default)]
    pub max_parallel: Option<usize>,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub defaults: BatchDefaults,
    pub tasks: Vec<BatchTaskItem>,
}

#[derive(Clone, Debug)]
pub struct PreparedBatchSubmission {
    pub batch_id: String,
    pub manifest: BatchManifest,
    pub checkpoint: BatchCheckpoint,
}

/// Parse the canonical `preset:<name> [args...]` syntax accepted by MCP batch
/// submission. Leading/trailing whitespace and an empty preset name are
/// rejected so a malformed value can never fall through to raw shell execution.
pub fn parse_preset_acceptance_command(command: &str) -> Result<(String, Vec<String>), String> {
    if command.trim() != command {
        return Err(
            "preset acceptance commands must not have leading or trailing whitespace".into(),
        );
    }
    let spec = command
        .strip_prefix("preset:")
        .ok_or_else(|| "acceptance commands must start with preset:".to_owned())?;
    if spec.is_empty() || spec.chars().next().is_some_and(char::is_whitespace) {
        return Err(
            "preset acceptance commands require a non-empty preset name immediately after preset:"
                .into(),
        );
    }
    let mut parts = spec.split_whitespace();
    let name = parts.next().unwrap_or_default();
    if name.is_empty() {
        return Err("preset acceptance commands require a non-empty preset name".into());
    }
    Ok((name.to_owned(), parts.map(str::to_owned).collect()))
}

fn canonical_preset_command(name: &str, args: &[String]) -> String {
    let mut canonical = format!("preset:{name}");
    for arg in args {
        canonical.push(' ');
        canonical.push_str(arg);
    }
    canonical
}

/// Validate an inline batch submitted through the local MCP orchestration surface.
/// File-backed task prompts and relative attachments are intentionally excluded so
/// a remote worker cannot turn batch submission into an arbitrary local file read.
#[allow(clippy::too_many_arguments)]
pub fn prepare_batch_submission(
    mut manifest: BatchManifest,
    max_parallel: Option<usize>,
    base_ref: Option<&str>,
    stop_on_error: bool,
    workspace_root: &Path,
) -> Result<PreparedBatchSubmission, String> {
    if manifest.defaults.attach_any == Some(true) {
        return Err(
            "defaults.attach_any=true is not accepted by batch_submit; explicit sensitive-file bypass is host-only"
                .into(),
        );
    }
    for task in &mut manifest.tasks {
        let label = task.id.as_deref().unwrap_or("<unnamed>");
        if task.task_file.is_some() {
            return Err(format!(
                "task '{label}': task_file is not accepted by batch_submit; inline the prompt"
            ));
        }
        if task
            .attach
            .iter()
            .any(|attachment| !attachment.starts_with('@'))
        {
            return Err(format!(
                "task '{label}': batch_submit only accepts @name attachment references"
            ));
        }
        if task.attach_any == Some(true) {
            return Err(format!(
                "task '{label}': attach_any=true is not accepted by batch_submit; explicit sensitive-file bypass is host-only"
            ));
        }
        let mut acceptance = Vec::with_capacity(task.acceptance.len());
        for command in &task.acceptance {
            let (name, args) = parse_preset_acceptance_command(command).map_err(|error| {
                format!(
                    "task '{label}': batch_submit acceptance commands must use a canonical operator-configured preset: entry, got '{command}': {error}"
                )
            })?;
            acceptance.push(canonical_preset_command(&name, &args));
        }
        task.acceptance = acceptance;
    }
    let root = fs::canonicalize(workspace_root)
        .map_err(|error| format!("cannot resolve batch workspace: {error}"))?;
    let mut plan = validate_and_plan_manifest(
        manifest,
        max_parallel,
        base_ref,
        false,
        false,
        stop_on_error,
        &root,
        0,
    )?;
    for task in &plan.tasks {
        if let Some(workspace) = task
            .item
            .workspace
            .as_deref()
            .or(plan.defaults.workspace.as_deref())
        {
            let candidate = if workspace.is_absolute() {
                workspace.to_path_buf()
            } else {
                root.join(workspace)
            };
            let candidate = fs::canonicalize(&candidate).map_err(|error| {
                format!(
                    "task '{}': cannot resolve workspace {}: {error}",
                    task.id,
                    candidate.display()
                )
            })?;
            if candidate != root {
                return Err(format!(
                    "task '{}': batch_submit workspace must match the gateway workspace",
                    task.id
                ));
            }
        }
    }
    validate_batch_context_files(&mut plan, &root, Some(&root))?;
    let now = Utc::now().to_rfc3339();
    let checkpoint = BatchCheckpoint {
        schema_version: BATCH_CHECKPOINT_SCHEMA_VERSION,
        batch_id: plan.batch_id.clone(),
        status: "queued".into(),
        max_parallel: plan.max_parallel,
        workspace_root: Some(root),
        manifest_json: Some(
            serde_json::to_value(&plan.inlined_manifest)
                .map_err(|error| format!("cannot encode batch manifest: {error}"))?,
        ),
        created_at: now.clone(),
        updated_at: now.clone(),
        items: plan
            .tasks
            .iter()
            .map(|task| BatchCheckpointItem {
                id: task.id.clone(),
                index: task.index,
                status: "queued".into(),
                send_phase: "not_sent".into(),
                updated_at: now.clone(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    Ok(PreparedBatchSubmission {
        batch_id: plan.batch_id,
        manifest: plan.inlined_manifest,
        checkpoint,
    })
}

#[derive(Clone, Debug)]
pub struct BatchCliOptions {
    pub batch_file: Option<PathBuf>,
    pub resume: Option<String>,
    pub max_parallel: Option<usize>,
    pub base_ref: Option<String>,
    pub export_patch_only: bool,
    pub share_cargo_target: bool,
    pub port: u16,
    pub cdp_port: u16,
    pub mention: Option<String>,
    pub ui_mode: Option<String>,
    pub task_reasoning: Option<TaskReasoning>,
    pub web_model_candidates: Vec<String>,
    pub stop_on_error: bool,
    pub max_stdout_bytes: usize,
    pub report_path: Option<PathBuf>,
    pub format: OutputFormat,
    pub selectors_path: Option<PathBuf>,
    pub backend: Option<DelegateBackend>,
    pub api_base: Option<String>,
    pub api_model: Option<String>,
    pub escalate_model: Option<String>,
    pub max_turns: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchItemCompact {
    pub id: String,
    pub index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub status: String,
    pub exit_code: i32,
    pub exit_reason: String,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_sec: Option<u64>,
    #[serde(default)]
    pub prompt_truncated_bytes: usize,
    #[serde(default)]
    pub model_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalated_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_diff_stat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_worktree: Option<String>,
    #[serde(default, skip_serializing_if = "TaskMetrics::is_zero")]
    pub metrics: TaskMetrics,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchDelegateReport {
    pub batch_id: String,
    pub status: String,
    pub exit_code: i32,
    pub exit_reason: String,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped: usize,
    pub duration_ms: u64,
    #[serde(default = "default_one")]
    pub max_parallel: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    pub items: Vec<BatchItemCompact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_error: Option<String>,
    #[serde(default, skip_serializing_if = "BatchMetrics::is_zero")]
    pub metrics: BatchMetrics,
}

fn generate_batch_id() -> String {
    let mut bytes = [0u8; 3];
    rand::fill(&mut bytes);
    format!(
        "batch_{}_{:02x}{:02x}{:02x}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        bytes[0],
        bytes[1],
        bytes[2]
    )
}

pub fn batch_exit_code_priority(code: i32) -> u8 {
    match code {
        EXIT_NEEDS_HUMAN => 13,
        EXIT_RATE_LIMITED => 12,
        EXIT_GATEWAY_UNREACHABLE => 11,
        EXIT_CDP_UNAVAILABLE => 10,
        EXIT_GATE_MISMATCH => 9,
        EXIT_WORKSPACE_CONFLICT => 8,
        EXIT_REVIEW_REJECTED => 7,
        EXIT_FAILED => 6,
        EXIT_TIMED_OUT => 5,
        EXIT_NEEDS_INPUT => 4,
        EXIT_COMPLETED_UNREPORTED => 3,
        EXIT_CANCELLED => 2,
        EXIT_COMPLETED => 0,
        _ => 1,
    }
}

pub fn aggregate_batch_exit_code(codes: &[i32]) -> i32 {
    codes
        .iter()
        .copied()
        .filter(|&c| c != EXIT_COMPLETED)
        .max_by_key(|&c| batch_exit_code_priority(c))
        .unwrap_or(EXIT_COMPLETED)
}

pub(super) fn is_blocking_batch_exit(code: i32) -> bool {
    matches!(
        code,
        EXIT_NEEDS_HUMAN | EXIT_GATEWAY_UNREACHABLE | EXIT_CDP_UNAVAILABLE | EXIT_RATE_LIMITED
    )
}

fn is_critical_batch_item(item: &BatchItemCompact) -> bool {
    item.send_phase.as_deref() == Some("send_state_unknown")
        || item.retained_worktree.is_some()
        || item.exit_code != EXIT_COMPLETED
}

pub fn serialize_bounded_batch_json(report: &BatchDelegateReport, max_bytes: usize) -> String {
    if let Ok(pretty) = serde_json::to_string_pretty(report)
        && pretty.len() <= max_bytes
    {
        return pretty;
    }
    let mut trimmed = report.clone();
    if let Ok(compact) = serde_json::to_string(&trimmed)
        && compact.len() <= max_bytes
    {
        return compact;
    }
    // Step 2a: shrink summaries on ordinary completed items first.
    for cap in [128usize, 48, 0] {
        for item in &mut trimmed.items {
            if is_critical_batch_item(item) {
                continue;
            }
            if cap == 0 {
                item.summary = None;
            } else if let Some(ref mut s) = item.summary {
                *s = truncate_utf8(s, cap, "…");
            }
        }
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    // Step 2b: shrink summaries on all items.
    for cap in [128usize, 48, 0] {
        for item in &mut trimmed.items {
            if cap == 0 {
                item.summary = None;
            } else if let Some(ref mut s) = item.summary {
                *s = truncate_utf8(s, cap, "…");
            }
        }
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    // Step 3a: clear report_path on ordinary completed items first.
    for item in &mut trimmed.items {
        if !is_critical_batch_item(item) {
            item.report_path = None;
        }
    }
    if let Ok(compact) = serde_json::to_string(&trimmed)
        && compact.len() <= max_bytes
    {
        return compact;
    }
    // Step 3b: clear report_path on all items.
    for item in &mut trimmed.items {
        item.report_path = None;
    }
    if let Ok(compact) = serde_json::to_string(&trimmed)
        && compact.len() <= max_bytes
    {
        return compact;
    }
    // Step 4: drop ordinary completed items before ever dropping critical items.
    while let Some(pos) = trimmed
        .items
        .iter()
        .rposition(|item| !is_critical_batch_item(item))
    {
        trimmed.items.remove(pos);
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    while !trimmed.items.is_empty() {
        trimmed.items.truncate(trimmed.items.len() / 2);
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    // Step 5: minimal fallback JSON.
    let mut minimal =
        serde_json::json!({"exit_code":report.exit_code,"truncated":true,"total":report.total});
    if report.report_error.is_some() {
        minimal["report_error"] = true.into();
    }
    if let Some(seconds) = report.retry_after_sec {
        minimal["retry_after_sec"] = seconds.into();
    }
    if let Some(ref reason) = report.paused_reason {
        let mut candidate = minimal.clone();
        candidate["paused_reason"] = reason.clone().into();
        if candidate.to_string().len() <= max_bytes {
            minimal = candidate;
        }
    }
    if let Some(ref path) = report.checkpoint_path {
        let mut candidate = minimal.clone();
        candidate["checkpoint_path"] = path.clone().into();
        if candidate.to_string().len() <= max_bytes {
            minimal = candidate;
        }
    }
    let compact = minimal.to_string();
    if compact.len() <= max_bytes {
        return compact;
    }
    let fallback = format!("{{\"exit_code\":{},\"truncated\":true}}", report.exit_code);
    if fallback.len() <= max_bytes {
        fallback
    } else if max_bytes >= 2 {
        "{}".into()
    } else {
        String::new()
    }
}

fn write_batch_report(
    report: &mut BatchDelegateReport,
    root: Option<&Path>,
    override_path: Option<&Path>,
) {
    let root = root.unwrap_or(Path::new("."));
    let default = root
        .join(".mcp-trash")
        .join("reports")
        .join(format!("{}.json", report.batch_id));
    let requested = override_path
        .map(|p| root.join(p))
        .unwrap_or_else(|| default.clone());
    let save = |report: &BatchDelegateReport, target: &Path| -> io::Result<String> {
        let parent = target
            .parent()
            .ok_or_else(|| io::Error::other("missing report parent"))?;
        fs::create_dir_all(parent)?;
        let path = parent.canonicalize()?.join(
            target
                .file_name()
                .ok_or_else(|| io::Error::other("missing report name"))?,
        );
        let display = strip_verbatim_prefix(&path).display().to_string();
        let mut saved = report.clone();
        saved.report_path = Some(display.clone());
        crate::runtime_state::write_atomic(
            &path,
            &crate::budgets::encode_json(&saved, crate::budgets::REPORT_BYTES)?,
        )?;
        Ok(display)
    };
    match save(report, &requested) {
        Ok(path) => report.report_path = Some(path),
        Err(error) => {
            report.report_error = Some(format!(
                "failed to save batch report at {}: {error}",
                requested.display()
            ));
            if requested != default {
                match save(report, &default) {
                    Ok(path) => report.report_path = Some(path),
                    Err(error) => report
                        .report_error
                        .as_mut()
                        .unwrap()
                        .push_str(&format!("; fallback failed: {error}")),
                }
            }
            eprintln!(
                "gemlatch delegate-batch: {}",
                report.report_error.as_deref().unwrap()
            );
        }
    }
}

fn batch_error(cli: &BatchCliOptions, error: DelegateError) -> i32 {
    eprintln!("gemlatch delegate-batch: {}", error.message);
    let code = error.kind.exit_code();
    if cli.format == OutputFormat::Json {
        let detail = emit_error_json(&error);
        if detail.len() < cli.max_stdout_bytes {
            println!("{detail}");
        } else if cli.max_stdout_bytes >= 40 {
            println!(
                "{{\"exit_code\":{code},\"error\":\"{}\"}}",
                error.kind.reason()
            );
        }
    }
    code
}

fn read_input(path: &Path, limit: usize) -> io::Result<String> {
    String::from_utf8(crate::budgets::read_file(path, limit)?)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn normalize_write_pattern(raw: &str) -> String {
    let mut normalized = raw.trim().replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_owned();
    }
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        normalized.to_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        normalized
    }
}

fn is_catch_all_write_pattern(pat: &str) -> bool {
    matches!(pat, "" | "." | "*" | "**" | "**/*")
}

fn has_glob_meta(segment: &str) -> bool {
    segment.contains(['*', '?', '[', '{'])
}

fn static_prefix_segments(pat: &str) -> (Vec<&str>, bool) {
    let mut prefix = Vec::new();
    let mut has_wildcard = false;
    for seg in pat.split('/').filter(|s| !s.is_empty()) {
        if has_glob_meta(seg) {
            has_wildcard = true;
            break;
        }
        prefix.push(seg);
    }
    (prefix, has_wildcard)
}

fn instantiate_glob_sample(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len() + 16);
    let bytes = pat.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'*' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                out.push_str("__dir__/__sub__");
                i += 2;
            } else {
                out.push_str("__seg__");
                i += 1;
            }
        } else if bytes[i] == b'?' {
            out.push('x');
            i += 1;
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn sample_paths_for_glob(pat: &str, prefix: &[&str], has_wildcard: bool) -> Vec<String> {
    if !has_wildcard {
        return vec![pat.to_owned()];
    }
    let mut samples = vec![instantiate_glob_sample(pat)];
    let joined = prefix.join("/");
    if !joined.is_empty() {
        samples.push(joined.clone());
        samples.push(format!("{joined}/__sample__"));
        samples.push(format!("{joined}/__sample__/file"));
    } else {
        samples.push("__sample__".to_owned());
        samples.push("__sample__/file".to_owned());
    }
    samples
}

fn compile_overlap_matcher(pat: &str) -> Option<globset::GlobMatcher> {
    globset::GlobBuilder::new(pat)
        .literal_separator(true)
        .case_insensitive(cfg!(any(windows, target_os = "macos")))
        .backslash_escape(true)
        .build()
        .ok()
        .map(|g| g.compile_matcher())
}

pub(super) fn write_patterns_overlap(raw_a: &str, raw_b: &str) -> bool {
    let a = normalize_write_pattern(raw_a);
    let b = normalize_write_pattern(raw_b);
    if a == b || is_catch_all_write_pattern(&a) || is_catch_all_write_pattern(&b) {
        return true;
    }
    let (prefix_a, wild_a) = static_prefix_segments(&a);
    let (prefix_b, wild_b) = static_prefix_segments(&b);
    let prefix_related = (prefix_a.len() <= prefix_b.len() && prefix_b.starts_with(&prefix_a))
        || (prefix_b.len() <= prefix_a.len() && prefix_a.starts_with(&prefix_b));
    if !prefix_related {
        return false;
    }
    let samples_a = sample_paths_for_glob(&a, &prefix_a, wild_a);
    let samples_b = sample_paths_for_glob(&b, &prefix_b, wild_b);
    let matcher_a = compile_overlap_matcher(&a);
    let matcher_b = compile_overlap_matcher(&b);
    if let Some(ref ma) = matcher_a
        && samples_b.iter().any(|s| ma.is_match(s))
    {
        return true;
    }
    if let Some(ref mb) = matcher_b
        && samples_a.iter().any(|s| mb.is_match(s))
    {
        return true;
    }
    false
}

#[derive(Clone, Debug)]
pub(super) struct PlannedBatchTask {
    pub(super) id: String,
    pub(super) index: usize,
    pub(super) item: BatchTaskItem,
    pub(super) prompt: String,
    pub(super) effective_access: TaskAccess,
    pub(super) isolate_effective: bool,
    pub(super) export_patch_only: bool,
    pub(super) share_cargo_target: bool,
    pub(super) dep_indices: Vec<usize>,
    pub(super) exclusive_group: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct BatchPlan {
    pub(super) batch_id: String,
    pub(super) max_parallel: usize,
    pub(super) swarm: bool,
    pub(super) base_ref: String,
    pub(super) needs_base_head: bool,
    pub(super) has_dag_or_isolation: bool,
    pub(super) stop_on_error: bool,
    pub(super) defaults: BatchDefaults,
    pub(super) tasks: Vec<PlannedBatchTask>,
    pub(super) inlined_manifest: BatchManifest,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validate_and_plan_manifest(
    mut manifest: BatchManifest,
    cli_max_parallel: Option<usize>,
    cli_base_ref: Option<&str>,
    cli_export_patch_only: bool,
    cli_share_cargo_target: bool,
    cli_stop_on_error: bool,
    manifest_dir: &Path,
    mut input_bytes: usize,
) -> Result<BatchPlan, String> {
    if manifest.tasks.is_empty() {
        return Err("batch manifest must contain at least one task".into());
    }
    let max_parallel = cli_max_parallel
        .or(manifest.max_parallel)
        .unwrap_or(DEFAULT_MAX_PARALLEL);
    if max_parallel == 0 || max_parallel > MAX_PARALLEL_LIMIT {
        return Err(format!(
            "max_parallel must be between 1 and {MAX_PARALLEL_LIMIT}, got {max_parallel}"
        ));
    }
    let batch_id = match manifest
        .batch_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(explicit) => {
            validate_batch_id(explicit)
                .map_err(|e| format!("invalid batch_id '{explicit}': {e}"))?;
            explicit.to_owned()
        }
        None => generate_batch_id(),
    };
    if manifest.defaults.task_reasoning.is_some() && manifest.defaults.web_model.is_some() {
        return Err("defaults: web_model and task_reasoning are mutually exclusive".into());
    }

    let mut id_to_index: HashMap<String, usize> = HashMap::with_capacity(manifest.tasks.len());
    let mut planned: Vec<PlannedBatchTask> = Vec::with_capacity(manifest.tasks.len());
    let mut inlined_tasks: Vec<BatchTaskItem> = Vec::with_capacity(manifest.tasks.len());

    for (idx, mut item) in manifest.tasks.drain(..).enumerate() {
        let label = match item.id.clone() {
            Some(raw) => {
                if raw.trim().is_empty() {
                    return Err(format!("task at index {idx} has an empty id"));
                }
                raw
            }
            None => format!("item_{}", idx + 1),
        };
        if id_to_index.insert(label.clone(), idx).is_some() {
            return Err(format!("duplicate task id '{label}' in batch manifest"));
        }
        if let Some(mode) = item.mode.as_deref()
            && !matches!(mode, "new" | "continue")
        {
            return Err(format!("task '{label}' has unsupported mode '{mode}'"));
        }
        if item.access == Some(TaskAccess::ReadOnly)
            && matches!(
                item.template,
                Some(TaskTemplate::Build | TaskTemplate::Test)
            )
        {
            return Err(format!(
                "task '{label}': access 'read_only' conflicts with write template"
            ));
        }
        if item.access == Some(TaskAccess::Write)
            && matches!(
                item.template,
                Some(TaskTemplate::Recon | TaskTemplate::Review)
            )
        {
            return Err(format!(
                "task '{label}': access 'write' conflicts with read-only template"
            ));
        }
        let effective_access = item.access.unwrap_or_else(|| {
            if item.template.is_some_and(TaskTemplate::is_read_only) {
                TaskAccess::ReadOnly
            } else {
                TaskAccess::Write
            }
        });
        if effective_access == TaskAccess::ReadOnly {
            if !item.acceptance.is_empty() {
                return Err(format!(
                    "task '{label}': read-only tasks cannot run acceptance commands"
                ));
            }
            if !item.allow_write.is_empty() || !item.forbid_write.is_empty() {
                return Err(format!(
                    "task '{label}': read-only tasks cannot configure allow_write or forbid_write"
                ));
            }
        } else {
            WriteFence::new(item.allow_write.clone(), item.forbid_write.clone())
                .map_err(|e| format!("task '{label}': {e}"))?;
        }
        if item.task_reasoning.is_some() && item.web_model.is_some() {
            return Err(format!(
                "task '{label}': web_model and task_reasoning are mutually exclusive"
            ));
        }
        if max_parallel > 1 {
            if item.mode.as_deref() == Some("continue") {
                return Err(format!(
                    "task '{label}': mode 'continue' is not allowed when max_parallel > 1"
                ));
            }
            if effective_access == TaskAccess::Write
                && item.isolate.or(manifest.defaults.isolate) == Some(false)
            {
                return Err(format!(
                    "task '{label}': write tasks cannot set isolate=false when max_parallel > 1"
                ));
            }
        }

        let prompt = match (item.prompt.take(), item.task_file.as_ref()) {
            (Some(text), None) if !text.trim().is_empty() => text,
            (None, Some(tf)) => {
                let path = manifest_dir.join(tf);
                let text = match read_input(
                    &path,
                    crate::budgets::TASK_INPUT_BYTES.min(BATCH_BYTES.saturating_sub(input_bytes)),
                ) {
                    Ok(text) if !text.trim().is_empty() => text,
                    Ok(_) => {
                        return Err(format!(
                            "task '{label}' task_file {} is empty",
                            path.display()
                        ));
                    }
                    Err(err) => {
                        return Err(format!(
                            "task '{label}' cannot read task_file {}: {err}",
                            path.display()
                        ));
                    }
                };
                input_bytes += text.len();
                text
            }
            _ => {
                return Err(format!(
                    "task '{label}' must specify either non-empty prompt or task_file"
                ));
            }
        };
        if prompt.len() > crate::budgets::TASK_INPUT_BYTES {
            return Err(format!("task '{label}' exceeds 1 MiB"));
        }

        let isolate_effective = if effective_access == TaskAccess::Write {
            item.isolate
                .or(manifest.defaults.isolate)
                .unwrap_or(max_parallel > 1)
        } else {
            false
        };
        let export_patch_only = cli_export_patch_only
            || item
                .export_patch_only
                .or(manifest.defaults.export_patch_only)
                .unwrap_or(false);
        let share_cargo_target = cli_share_cargo_target
            || item
                .share_cargo_target
                .or(manifest.defaults.share_cargo_target)
                .unwrap_or(false);
        let exclusive_group = item
            .exclusive_group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let context_files = item
            .context_files
            .clone()
            .unwrap_or_else(|| manifest.defaults.context_files.clone());
        for context in &context_files {
            if context.is_empty() || context.len() > 512 {
                return Err(format!(
                    "task '{label}': context_files entries must be 1..=512 bytes"
                ));
            }
            if context.contains('\0')
                || Path::new(context)
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err(format!(
                    "task '{label}': context path '{context}' contains an unsafe component"
                ));
            }
        }
        item.context_files = Some(context_files);

        let mut inlined_item = item.clone();
        inlined_item.id = Some(label.clone());
        inlined_item.prompt = Some(prompt.clone());
        inlined_item.task_file = None;
        inlined_item.isolate = Some(isolate_effective);
        inlined_item.export_patch_only = Some(export_patch_only);
        inlined_item.share_cargo_target = Some(share_cargo_target);
        for attachment in &mut inlined_item.attach {
            if !attachment.starts_with('@') && Path::new(attachment).is_relative() {
                let candidate = manifest_dir.join(&*attachment);
                if candidate.exists() {
                    *attachment = std::path::absolute(candidate)
                        .map_err(|e| format!("cannot resolve attachment: {e}"))?
                        .to_string_lossy()
                        .into_owned();
                }
            }
        }
        inlined_tasks.push(inlined_item);

        planned.push(PlannedBatchTask {
            id: label,
            index: idx,
            item,
            prompt,
            effective_access,
            isolate_effective,
            export_patch_only,
            share_cargo_target,
            dep_indices: Vec::new(),
            exclusive_group,
        });
    }

    // Validate depends_on targets and detect cycles via Kahn's algorithm.
    let n = planned.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_degree: Vec<usize> = vec![0; n];
    for idx in 0..n {
        let mut seen_deps: HashSet<usize> = HashSet::new();
        let task_id = planned[idx].id.clone();
        let deps = planned[idx].item.depends_on.clone();
        for dep in deps {
            if dep == task_id {
                return Err(format!("task '{task_id}' cannot depend on itself"));
            }
            let Some(&dep_idx) = id_to_index.get(&dep) else {
                return Err(format!("task '{task_id}' depends_on unknown task '{dep}'"));
            };
            if seen_deps.insert(dep_idx) {
                planned[idx].dep_indices.push(dep_idx);
                adj[dep_idx].push(idx);
                in_degree[idx] += 1;
            }
        }
    }
    let mut queue: VecDeque<usize> = in_degree
        .iter()
        .enumerate()
        .filter_map(|(i, &deg)| (deg == 0).then_some(i))
        .collect();
    let mut visited = 0usize;
    while let Some(u) = queue.pop_front() {
        visited += 1;
        for &v in &adj[u] {
            in_degree[v] -= 1;
            if in_degree[v] == 0 {
                queue.push_back(v);
            }
        }
    }
    if visited != n {
        return Err("dependency cycle detected in batch manifest depends_on graph".into());
    }

    // Concurrent-mode cross-task checks.
    if max_parallel > 1 {
        let mut common_workspace: Option<Option<&Path>> = None;
        for task in &planned {
            let eff_ws = task
                .item
                .workspace
                .as_deref()
                .or(manifest.defaults.workspace.as_deref());
            match common_workspace {
                None => common_workspace = Some(eff_ws),
                Some(prev) if prev != eff_ws => {
                    return Err(format!(
                        "task '{}' overrides workspace in a concurrent batch; all concurrent tasks must share one workspace",
                        task.id
                    ));
                }
                _ => {}
            }
        }

        // Reachability matrix: reachable[u][v] == true iff v transitively depends on u.
        let mut reachable = vec![vec![false; n]; n];
        for start in 0..n {
            let mut stack = adj[start].clone();
            while let Some(next) = stack.pop() {
                if !reachable[start][next] {
                    reachable[start][next] = true;
                    stack.extend_from_slice(&adj[next]);
                }
            }
        }

        for i in 0..n {
            if planned[i].effective_access != TaskAccess::Write
                || planned[i].item.allow_write.is_empty()
            {
                continue;
            }
            for j in (i + 1)..n {
                if planned[j].effective_access != TaskAccess::Write
                    || planned[j].item.allow_write.is_empty()
                {
                    continue;
                }
                if reachable[i][j] || reachable[j][i] {
                    continue;
                }
                if let (Some(g1), Some(g2)) = (
                    planned[i].exclusive_group.as_deref(),
                    planned[j].exclusive_group.as_deref(),
                ) && g1 == g2
                {
                    continue;
                }
                for pat_i in &planned[i].item.allow_write {
                    for pat_j in &planned[j].item.allow_write {
                        if write_patterns_overlap(pat_i, pat_j) {
                            return Err(format!(
                                "concurrent write tasks '{}' and '{}' have overlapping allow_write patterns '{}' and '{}'; add depends_on or a shared exclusive_group",
                                planned[i].id, planned[j].id, pat_i, pat_j
                            ));
                        }
                    }
                }
            }
        }
    }

    let needs_base_head = planned.iter().any(|t| t.isolate_effective);
    let has_dag_or_isolation = planned
        .iter()
        .any(|t| !t.dep_indices.is_empty() || t.isolate_effective);
    let base_ref = cli_base_ref
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            manifest
                .base_ref
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            manifest
                .defaults
                .base_ref
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "HEAD".to_owned());
    let stop_on_error = cli_stop_on_error || manifest.stop_on_error.unwrap_or(false);

    let inlined_manifest = BatchManifest {
        batch_id: Some(batch_id.clone()),
        stop_on_error: Some(stop_on_error),
        max_parallel: Some(max_parallel),
        base_ref: Some(base_ref.clone()),
        defaults: manifest.defaults.clone(),
        tasks: inlined_tasks,
    };

    Ok(BatchPlan {
        swarm: max_parallel > 1,
        batch_id,
        max_parallel,
        base_ref,
        needs_base_head,
        has_dag_or_isolation,
        stop_on_error,
        defaults: manifest.defaults,
        tasks: planned,
        inlined_manifest,
    })
}

async fn resolve_pinned_base_head(workspace_root: &Path, base_ref: &str) -> Result<String, String> {
    let mut cmd = crate::git_diff::git(workspace_root);
    cmd.args([
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{base_ref}^{{commit}}"),
    ]);
    let result = crate::process::run_with_capture(
        cmd,
        5000,
        4096,
        crate::process::CaptureMode::Prefix,
        CancellationToken::new(),
    )
    .await
    .map_err(|e| format!("failed to run git rev-parse for base_ref '{base_ref}': {e}"))?;
    let sha = result.stdout.trim();
    if result.exit_code == Some(0)
        && !result.timed_out
        && !result.truncated
        && matches!(sha.len(), 40 | 64)
        && sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        Ok(sha.to_owned())
    } else {
        let detail = result.stderr.trim();
        Err(format!(
            "failed to resolve base_ref '{base_ref}' to a Git commit in {}: {}",
            workspace_root.display(),
            if detail.is_empty() {
                "invalid commit reference"
            } else {
                detail
            }
        ))
    }
}

fn validate_batch_context_files(
    plan: &mut BatchPlan,
    manifest_dir: &Path,
    fallback_workspace: Option<&Path>,
) -> Result<(), String> {
    for index in 0..plan.tasks.len() {
        let task_id = plan.tasks[index].id.clone();
        let configured = plan.tasks[index]
            .item
            .workspace
            .clone()
            .or_else(|| plan.defaults.workspace.clone());
        let context_files = plan.tasks[index]
            .item
            .context_files
            .clone()
            .unwrap_or_default();
        if context_files.is_empty() && configured.is_none() && fallback_workspace.is_none() {
            continue;
        }
        let workspace = match configured.as_deref() {
            Some(path) if path.is_absolute() => path.to_path_buf(),
            Some(path) => {
                let beside_manifest = manifest_dir.join(path);
                if beside_manifest.exists() {
                    beside_manifest
                } else {
                    path.to_path_buf()
                }
            }
            None => fallback_workspace
                .map(Path::to_path_buf)
                .unwrap_or_else(|| manifest_dir.to_path_buf()),
        };
        let workspace = fs::canonicalize(&workspace).map_err(|error| {
            format!(
                "task '{}': cannot resolve context workspace {}: {error}",
                task_id,
                workspace.display()
            )
        })?;
        if configured.is_some() || !context_files.is_empty() {
            plan.tasks[index].item.workspace = Some(workspace.clone());
            if let Some(task) = plan.inlined_manifest.tasks.get_mut(index) {
                task.workspace = Some(workspace.clone());
            }
        }
        if context_files.is_empty() {
            continue;
        }
        let sandbox = SandboxPath::new(&workspace)
            .map_err(|error| format!("task '{task_id}': invalid context workspace: {error}"))?;
        let mut normalized = Vec::with_capacity(context_files.len());
        for context in &context_files {
            let resolved = sandbox.resolve_existing_readable(context).map_err(|error| {
                format!(
                    "task '{}': context_files entry '{context}' is outside or unavailable from workspace {}: {error}",
                    task_id,
                    workspace.display()
                )
            })?;
            if !resolved.path.is_file() {
                return Err(format!(
                    "task '{}': context_files entry '{context}' is not a regular file",
                    task_id
                ));
            }
            if resolved.in_extra_read_root || !resolved.path.starts_with(&workspace) {
                return Err(format!(
                    "task '{}': context_files entry '{context}' must resolve inside task workspace {}",
                    task_id,
                    workspace.display()
                ));
            }
            let relative = resolved
                .path
                .strip_prefix(&workspace)
                .map_err(|_| {
                    format!(
                        "task '{}': context_files entry '{context}' must resolve inside task workspace {}",
                        task_id,
                        workspace.display()
                    )
                })?
                .to_string_lossy()
                .replace('\\', "/");
            normalized.push(relative);
        }
        plan.tasks[index].item.context_files = Some(normalized.clone());
        if let Some(task) = plan.inlined_manifest.tasks.get_mut(index) {
            task.context_files = Some(normalized);
        }
    }
    Ok(())
}

async fn persist_checkpoint(
    port: u16,
    checkpoint: &mut BatchCheckpoint,
) -> Result<Option<String>, LocalHttpError> {
    checkpoint.updated_at = Utc::now().to_rfc3339();
    let path = format!("/local/batches/{}", checkpoint.batch_id);
    let resp = match post_json::<serde_json::Value>(port, &path, checkpoint, Duration::from_secs(5))
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            if matches!(&err, LocalHttpError::HttpStatus { status: 409, .. })
                && let Ok(current) =
                    get_json::<BatchCheckpoint>(port, &path, Duration::from_secs(5)).await
                && current.status == "cancelled"
            {
                // Cancellation increments the gateway revision. A scheduler
                // holding the previous revision must observe that durable
                // stop instead of treating the conflict as a gateway outage.
                checkpoint.status = "cancelled".into();
                checkpoint.paused_reason = None;
                checkpoint.revision = current.revision;
                return Ok(None);
            }
            return Err(err);
        }
    };
    // Older gateways do not acknowledge manifest reuse and need full snapshots.
    if let Some(hash) = resp["manifest_hash"].as_str().filter(|s| !s.is_empty()) {
        checkpoint.manifest_hash = hash.to_owned();
        checkpoint.manifest_json = None;
    }
    checkpoint.revision = resp["revision"].as_u64().ok_or_else(|| {
        LocalHttpError::Protocol("gateway did not acknowledge checkpoint revision".into())
    })?;
    if resp["status"] == "cancelled" {
        checkpoint.status = "cancelled".into();
        checkpoint.paused_reason = None;
    }
    Ok(resp
        .get("checkpoint_path")
        .and_then(|v| v.as_str())
        .map(str::to_owned))
}

fn item_from_report(
    id: String,
    index: usize,
    rep: &DelegateReport,
    prompt_truncated_bytes: usize,
    model_source: String,
) -> BatchItemCompact {
    let reason = rep.exit_reason.clone();
    BatchItemCompact {
        id,
        index,
        task_id: Some(rep.task_id.clone()),
        status: reason.clone(),
        exit_code: rep.exit_code,
        exit_reason: reason,
        duration_ms: rep.duration_ms,
        report_path: rep.report_path.clone(),
        summary: Some(truncate_utf8(&rep.summary, 200, "…")),
        retry_after_sec: rep.retry_after_sec,
        prompt_truncated_bytes,
        model_source,
        target_id: rep.target_id.clone(),
        isolation_branch: rep.isolation.as_ref().map(|i| i.isolation_branch.clone()),
        backend: rep.backend.clone(),
        api_model: rep.api_model.clone(),
        escalated_from: rep.escalated_from.clone(),
        acceptance_passed: rep.acceptance_passed,
        git_diff_stat: (!rep.git_diff_stat.is_empty()).then(|| rep.git_diff_stat.clone()),
        prompt_tokens: rep.prompt_tokens,
        completion_tokens: rep.completion_tokens,
        commit_sha: rep.isolation.as_ref().and_then(|i| i.commit_sha.clone()),
        send_phase: rep.send_phase.clone(),
        artifact_status: rep
            .isolation
            .as_ref()
            .and_then(|i| i.artifact_status.clone()),
        retained_worktree: rep
            .isolation
            .as_ref()
            .and_then(|i| i.retained_worktree.as_ref())
            .map(|p| strip_verbatim_prefix(p).display().to_string()),
        metrics: rep.metrics.clone(),
    }
}

fn item_from_error(
    id: String,
    index: usize,
    err: &DelegateError,
    duration_ms: u64,
    prompt_truncated_bytes: usize,
    model_source: String,
) -> BatchItemCompact {
    let code = err.kind.exit_code();
    let reason = err.kind.reason().to_owned();
    BatchItemCompact {
        id,
        index,
        task_id: None,
        status: reason.clone(),
        exit_code: code,
        exit_reason: reason,
        duration_ms,
        report_path: None,
        summary: Some(truncate_utf8(&err.message, 200, "…")),
        retry_after_sec: err.retry_after_sec,
        prompt_truncated_bytes,
        model_source,
        target_id: None,
        isolation_branch: None,
        backend: None,
        api_model: None,
        escalated_from: None,
        acceptance_passed: None,
        git_diff_stat: None,
        prompt_tokens: None,
        completion_tokens: None,
        commit_sha: None,
        send_phase: err.send_phase.clone(),
        artifact_status: None,
        retained_worktree: None,
        metrics: TaskMetrics {
            total_ms: duration_ms,
            ..Default::default()
        },
    }
}

fn skipped_item(id: String, index: usize, reason: String) -> BatchItemCompact {
    BatchItemCompact {
        id,
        index,
        task_id: None,
        status: "skipped".into(),
        exit_code: EXIT_LOCAL_ERROR,
        exit_reason: "skipped".into(),
        duration_ms: 0,
        report_path: None,
        summary: Some(reason),
        retry_after_sec: None,
        prompt_truncated_bytes: 0,
        model_source: String::new(),
        target_id: None,
        isolation_branch: None,
        backend: None,
        api_model: None,
        escalated_from: None,
        acceptance_passed: None,
        git_diff_stat: None,
        prompt_tokens: None,
        completion_tokens: None,
        commit_sha: None,
        send_phase: None,
        artifact_status: None,
        retained_worktree: None,
        metrics: TaskMetrics::default(),
    }
}

fn compact_from_checkpoint_item(cp: &BatchCheckpointItem) -> BatchItemCompact {
    let exit_code = cp.exit_code.unwrap_or_else(|| {
        if cp.status == "completed" {
            EXIT_COMPLETED
        } else {
            EXIT_LOCAL_ERROR
        }
    });
    let exit_reason = cp
        .exit_reason
        .clone()
        .unwrap_or_else(|| exit_reason_for_code(exit_code).to_owned());
    BatchItemCompact {
        id: cp.id.clone(),
        index: cp.index,
        task_id: cp.task_id.clone(),
        status: cp.status.clone(),
        exit_code,
        exit_reason,
        duration_ms: cp.duration_ms,
        report_path: cp.report_path.clone(),
        summary: cp.summary.clone().or_else(|| cp.error.clone()),
        retry_after_sec: cp.retry_after_sec,
        prompt_truncated_bytes: 0,
        model_source: String::new(),
        target_id: cp.target_id.clone(),
        isolation_branch: cp.isolation_branch.clone(),
        backend: None,
        api_model: None,
        escalated_from: None,
        acceptance_passed: None,
        git_diff_stat: None,
        prompt_tokens: None,
        completion_tokens: None,
        commit_sha: cp.commit_sha.clone(),
        send_phase: (!cp.send_phase.is_empty()).then(|| cp.send_phase.clone()),
        artifact_status: cp.artifact_status.clone(),
        retained_worktree: cp
            .retained_worktree
            .as_ref()
            .map(|p| strip_verbatim_prefix(p).display().to_string()),
        metrics: cp.metrics.clone(),
    }
}

fn update_checkpoint_item_from_compact(
    cp: &mut BatchCheckpointItem,
    compact: &BatchItemCompact,
    status_override: Option<&str>,
    retained_worktree_path: Option<PathBuf>,
) {
    cp.task_id = compact.task_id.clone();
    cp.status = status_override
        .map(str::to_owned)
        .unwrap_or_else(|| compact.status.clone());
    if let Some(ref phase) = compact.send_phase {
        cp.send_phase = phase.clone();
    }
    cp.exit_code = Some(compact.exit_code);
    cp.exit_reason = Some(compact.exit_reason.clone());
    cp.target_id = compact.target_id.clone();
    cp.isolation_branch = compact.isolation_branch.clone();
    cp.commit_sha = compact.commit_sha.clone();
    cp.retained_worktree =
        retained_worktree_path.or_else(|| compact.retained_worktree.as_ref().map(PathBuf::from));
    cp.artifact_status = compact.artifact_status.clone();
    cp.report_path = compact.report_path.clone();
    cp.summary = compact.summary.clone();
    cp.retry_after_sec = compact.retry_after_sec;
    cp.duration_ms = compact.duration_ms;
    cp.metrics = compact.metrics.clone();
    cp.updated_at = Utc::now().to_rfc3339();
}

#[allow(clippy::too_many_arguments)]
fn build_item_delegate_options(
    task: &PlannedBatchTask,
    plan: &BatchPlan,
    cli: &BatchCliOptions,
    manifest_dir: &Path,
    default_models: &[String],
    default_review_models: &[String],
    environment_models: &[String],
    environment_ui_mode: Option<&str>,
    pinned_base_head: Option<&str>,
    cancel_token: Option<CancellationToken>,
) -> (super::DelegateOptions, usize, String) {
    let explicit_models = task
        .item
        .web_model
        .clone()
        .map(|m| parse_web_model_candidates(&m.into_vec()))
        .unwrap_or_default();
    let (item_reasoning, item_models, model_source) =
        if task.item.task_reasoning.is_some() || !explicit_models.is_empty() {
            (task.item.task_reasoning, explicit_models, "item")
        } else if cli.task_reasoning.is_some() || !cli.web_model_candidates.is_empty() {
            (cli.task_reasoning, cli.web_model_candidates.clone(), "cli")
        } else if plan.defaults.task_reasoning.is_some() || !default_models.is_empty() {
            (
                plan.defaults.task_reasoning,
                default_models.to_vec(),
                "defaults",
            )
        } else if !environment_models.is_empty() {
            (None, environment_models.to_vec(), "environment")
        } else {
            (None, Vec::new(), "automatic")
        };
    let prompt_truncated_bytes = crate::task_bus::prompt_omitted_bytes(&task.prompt);
    if prompt_truncated_bytes > 0 {
        eprintln!(
            "task '{}': prompt truncated by {prompt_truncated_bytes} source bytes",
            task.id
        );
    }
    let continue_chat = task.item.mode.as_deref() == Some("continue");
    let attachments: Vec<String> = task
        .item
        .attach
        .iter()
        .map(|raw| {
            if !raw.starts_with('@') && !Path::new(raw).is_absolute() {
                let candidate = manifest_dir.join(raw);
                if candidate.exists() {
                    return candidate.to_string_lossy().into_owned();
                }
            }
            raw.clone()
        })
        .collect();
    let attach_any = task
        .item
        .attach_any
        .or(plan.defaults.attach_any)
        .unwrap_or(false);
    let timeout_sec = task
        .item
        .timeout_sec
        .or(plan.defaults.timeout_sec)
        .unwrap_or(600);
    let review_timeout_sec = plan.defaults.review_timeout_sec.unwrap_or(300);
    let cross_review = task
        .item
        .cross_review
        .or(plan.defaults.cross_review)
        .unwrap_or(false);

    let (managed, template, allowed_write_globs, forbidden_paths) =
        if task.effective_access == TaskAccess::ReadOnly {
            (
                None,
                Some(task.item.template.unwrap_or(TaskTemplate::Recon)),
                Vec::new(),
                Vec::new(),
            )
        } else if task.isolate_effective
            || (task
                .item
                .backend
                .or(cli.backend)
                .or(plan.defaults.backend)
                .unwrap_or_else(|| {
                    super::parse_backend(None, std::env::var("GEMLATCH_BACKEND").ok().as_deref())
                })
                == DelegateBackend::Api
                && task.item.isolate != Some(false)
                && plan.defaults.isolate != Some(false))
        {
            let managed_timeout = timeout_sec
                .saturating_add(if cross_review { review_timeout_sec } else { 0 })
                .saturating_add(60);
            let branch_name = if task
                .item
                .backend
                .or(cli.backend)
                .or(plan.defaults.backend)
                == Some(DelegateBackend::Api)
            {
                let safe_slug: String = task
                    .id
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '-' })
                    .collect();
                Some(format!("night-factory/{}/{}", plan.batch_id, safe_slug))
            } else {
                None
            };
            (
                Some(ManagedTaskRequest {
                    isolate: true,
                    base_ref: pinned_base_head.map(str::to_owned),
                    export_patch_only: task.export_patch_only,
                    share_cargo_target: task.share_cargo_target,
                    timeout_sec: managed_timeout,
                    worker_pid: Some(std::process::id()),
                    branch_name,
                }),
                task.item.template,
                task.item.allow_write.clone(),
                task.item.forbid_write.clone(),
            )
        } else {
            (
                None,
                task.item.template,
                task.item.allow_write.clone(),
                task.item.forbid_write.clone(),
            )
        };

    let allow_concurrent = plan.swarm;
    let launch_stagger_ms = if allow_concurrent {
        std::env::var("GEMLATCH_SWARM_STAGGER_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2000)
    } else {
        0
    };

    let opts = super::DelegateOptions {
        prompt: task.prompt.clone(),
        constraints: task.item.constraint.clone(),
        acceptance_criteria: task.item.acceptance_note.clone(),
        acceptance_commands: task.item.acceptance.clone(),
        acceptance_cwd: task.item.acceptance_cwd.clone(),
        acceptance_timeout_sec: task
            .item
            .acceptance_timeout_sec
            .or(plan.defaults.acceptance_timeout_sec)
            .unwrap_or(180),
        max_acceptance_retries: task
            .item
            .max_acceptance_retries
            .or(plan.defaults.max_acceptance_retries)
            .unwrap_or(3),
        template,
        context_files: task.item.context_files.clone().unwrap_or_default(),
        attachments,
        attach_any,
        review_feedback: None,
        port: cli.port,
        cdp_port: cli.cdp_port,
        mention: cli
            .mention
            .clone()
            .or_else(|| plan.defaults.mention.clone()),
        ui_mode: [
            task.item.ui_mode.as_deref(),
            cli.ui_mode.as_deref(),
            plan.defaults.ui_mode.as_deref(),
            environment_ui_mode,
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|mode| !mode.is_empty())
        .map(str::to_owned),
        model_source: Some(model_source.into()),
        task_reasoning: item_reasoning,
        web_model_candidates: item_models,
        continue_chat,
        tab_url: None,
        force: false,
        timeout_sec,
        wait_for_approval: super::parse_wait_for_approval(
            false,
            std::env::var("GEMLATCH_WAIT_FOR_APPROVAL").ok().as_deref(),
        ),
        approval_timeout_sec: plan.defaults.approval_timeout_sec.unwrap_or(180),
        cache_ttl_sec: 0,
        delete_chat_after: false,
        nudge_once: true,
        allow_text_sentinel: false,
        format: cli.format,
        selectors_path: cli.selectors_path.clone(),
        workspace: task
            .item
            .workspace
            .clone()
            .or_else(|| plan.defaults.workspace.clone()),
        report_path: None,
        max_stdout_bytes: cli.max_stdout_bytes,
        cross_review,
        review_model_candidates: default_review_models.to_vec(),
        review_timeout_sec,
        fail_on_review_blocker: task
            .item
            .fail_on_review_blocker
            .or(plan.defaults.fail_on_review_blocker)
            .unwrap_or(false),
        persist_session: true,
        batch_id: Some(plan.batch_id.clone()),
        batch_index: Some(task.index),
        allowed_write_globs,
        forbidden_paths,
        managed,
        detach: false,
        lease_owner: None,
        allow_concurrent,
        require_task_id: allow_concurrent,
        base_head: pinned_base_head.map(str::to_owned),
        launch_stagger_ms,
        cancel_token,
        dispatch_paused: None,
        backend: task
            .item
            .backend
            .or(cli.backend)
            .or(plan.defaults.backend)
            .unwrap_or_else(|| {
                super::parse_backend(None, std::env::var("GEMLATCH_BACKEND").ok().as_deref())
            }),
        api_base: task
            .item
            .api_base
            .clone()
            .or_else(|| cli.api_base.clone())
            .or_else(|| plan.defaults.api_base.clone()),
        api_model: task
            .item
            .api_model
            .clone()
            .or_else(|| cli.api_model.clone())
            .or_else(|| plan.defaults.api_model.clone()),
        escalate_model: task
            .item
            .escalate_model
            .clone()
            .or_else(|| cli.escalate_model.clone())
            .or_else(|| plan.defaults.escalate_model.clone()),
        max_turns: task
            .item
            .max_turns
            .or(cli.max_turns)
            .or(plan.defaults.max_turns),
    };
    (opts, prompt_truncated_bytes, model_source.to_owned())
}

fn mark_item_send_state_unknown(cp_item: &mut BatchCheckpointItem, summary: &str) {
    cp_item.status = "send_state_unknown".into();
    cp_item.send_phase = "send_state_unknown".into();
    cp_item.exit_code = Some(EXIT_CDP_UNAVAILABLE);
    cp_item.exit_reason = Some("send_state_unknown".into());
    if cp_item.summary.is_none() {
        cp_item.summary = Some(summary.to_owned());
    }
    cp_item.updated_at = Utc::now().to_rfc3339();
}

async fn reconcile_resume_checkpoint(
    port: u16,
    plan: &BatchPlan,
    cp: &mut BatchCheckpoint,
) -> HashMap<usize, BatchItemCompact> {
    let mut precompleted_map: HashMap<usize, BatchItemCompact> = HashMap::new();
    for task in &plan.tasks {
        let Some(cp_item) = cp.items.get_mut(task.index) else {
            continue;
        };
        if cp_item.status == "completed" || cp_item.exit_code == Some(EXIT_COMPLETED) {
            precompleted_map.insert(task.index, compact_from_checkpoint_item(cp_item));
            continue;
        }
        if cp_item.send_phase == "send_state_unknown" || cp_item.retained_worktree.is_some() {
            if cp_item.send_phase == "send_state_unknown" && cp_item.exit_code.is_none() {
                mark_item_send_state_unknown(
                    cp_item,
                    "Previous run ended with unknown send state; preserved without replay",
                );
            }
            precompleted_map.insert(task.index, compact_from_checkpoint_item(cp_item));
            continue;
        }
        if let Some(tid) = cp_item.task_id.clone() {
            let was_preparing_not_sent =
                cp_item.status == "preparing" && cp_item.send_phase == "not_sent";
            match get_json::<TaskEnvelope>(
                port,
                &format!("/local/tasks/{tid}"),
                Duration::from_secs(4),
            )
            .await
            {
                Ok(env) => {
                    if env.task.status.is_terminal() {
                        use crate::task_bus::TaskStatus;
                        let blocked_before_send = cp_item.send_phase == "not_sent"
                            && matches!(cp_item.status.as_str(), "needs_human" | "rate_limited")
                            && matches!(
                                env.task.status,
                                TaskStatus::NeedsHuman | TaskStatus::RateLimited
                            )
                            && env.delegate_report.as_ref().is_none_or(|report| {
                                report.send_phase.as_deref() == Some("not_sent")
                                    && report
                                        .isolation
                                        .as_ref()
                                        .is_none_or(|iso| iso.retained_worktree.is_none())
                            });
                        if blocked_before_send
                            || (was_preparing_not_sent && env.task.status == TaskStatus::Cancelled)
                        {
                            *cp_item = BatchCheckpointItem {
                                id: task.id.clone(),
                                index: task.index,
                                status: "queued".into(),
                                send_phase: "not_sent".into(),
                                updated_at: Utc::now().to_rfc3339(),
                                ..Default::default()
                            };
                            continue;
                        }
                        let rep = report_from_envelope(&env);
                        let compact =
                            item_from_report(task.id.clone(), task.index, &rep, 0, String::new());
                        update_checkpoint_item_from_compact(
                            cp_item,
                            &compact,
                            None,
                            rep.isolation
                                .as_ref()
                                .and_then(|i| i.retained_worktree.clone()),
                        );
                        precompleted_map.insert(task.index, compact);
                        continue;
                    }
                    // Still active on gateway — never re-dispatch.
                    cp_item.summary = Some(
                        "Task is still active on gateway; skipped re-dispatch on resume".into(),
                    );
                    precompleted_map.insert(task.index, compact_from_checkpoint_item(cp_item));
                    continue;
                }
                Err(LocalHttpError::HttpStatus { status: 404, .. }) if was_preparing_not_sent => {
                    // Verified absent before send — safe to re-queue.
                    cp_item.task_id = None;
                    cp_item.status = "queued".into();
                    cp_item.send_phase = "not_sent".into();
                    cp_item.exit_code = None;
                    cp_item.exit_reason = None;
                    cp_item.updated_at = Utc::now().to_rfc3339();
                    continue;
                }
                Err(_) => {
                    // 404 or unreachable with non-preparing/post-send state — fail closed without replay.
                    mark_item_send_state_unknown(
                        cp_item,
                        "Could not verify prior task state on gateway; preserved without replay",
                    );
                    precompleted_map.insert(task.index, compact_from_checkpoint_item(cp_item));
                    continue;
                }
            }
        }

        // CRITICAL FAIL-CLOSED RULE: never auto-requeue running or post-send items.
        if cp_item.status == "running"
            || matches!(
                cp_item.send_phase.as_str(),
                "sending" | "sent" | "send_state_unknown"
            )
        {
            mark_item_send_state_unknown(
                cp_item,
                "Previous run crashed while running/sending without a recorded task_id; preserved without replay",
            );
            precompleted_map.insert(task.index, compact_from_checkpoint_item(cp_item));
            continue;
        }

        let safe_to_requeue = matches!(
            cp_item.status.as_str(),
            "queued" | "skipped" | "paused" | "preparing"
        ) && cp_item.send_phase == "not_sent"
            && cp_item.task_id.is_none();
        if safe_to_requeue {
            cp_item.status = "queued".into();
            cp_item.send_phase = "not_sent".into();
            cp_item.exit_code = None;
            cp_item.exit_reason = None;
            cp_item.updated_at = Utc::now().to_rfc3339();
        } else {
            precompleted_map.insert(task.index, compact_from_checkpoint_item(cp_item));
        }
    }
    precompleted_map
}

pub(super) fn report_from_envelope(env: &TaskEnvelope) -> DelegateReport {
    if let Some(report) = env.delegate_report.as_ref() {
        return report.clone();
    }
    let mut report = DelegateReport::from_task(&env.task);
    copy_heartbeat_metrics(&mut report, &env.mcp_heartbeat);
    report
}

pub(super) fn copy_heartbeat_metrics(report: &mut DelegateReport, heartbeat: &McpHeartbeat) {
    report.mcp_tool_calls = heartbeat.total_calls_for_task;
    report.metrics.mcp_tool_calls = heartbeat.total_calls_for_task;
    report.metrics.mcp_tool_time_ms = heartbeat.total_tool_duration_ms;
}

pub async fn run_delegate_batch(cli: BatchCliOptions) -> i32 {
    let started = Instant::now();
    let invalid = |message: String| {
        batch_error(
            &cli,
            DelegateError::new(DelegateErrorKind::LocalError, message),
        )
    };
    if cli.max_stdout_bytes < 40 {
        return invalid("--max-stdout-bytes must be at least 40 including the newline".into());
    }
    match (cli.batch_file.as_ref(), cli.resume.as_deref()) {
        (Some(_), Some(_)) => {
            return invalid("cannot specify both --batch-file and --resume".into());
        }
        (None, None) => {
            return invalid("either --batch-file or --resume must be provided".into());
        }
        _ => {}
    }

    let is_resume = cli.resume.is_some();
    // Hold this across checkpoint reads, dispatch and the final report, including on resume.
    let _scheduler_lock;
    let acquire_scheduler = |id: &str| {
        WorkspaceLock::acquire_batch(cli.port, id).map_err(|e| {
            batch_error(
                &cli,
                DelegateError::new(
                    DelegateErrorKind::WorkspaceConflict,
                    format!("cannot acquire batch '{id}': {e}"),
                ),
            )
        })
    };
    let (mut plan, manifest_dir, mut checkpoint, mut precompleted): (
        BatchPlan,
        PathBuf,
        BatchCheckpoint,
        HashMap<usize, BatchItemCompact>,
    ) = if let Some(resume_id) = cli.resume.as_deref() {
        if let Err(err) = validate_batch_id(resume_id) {
            return invalid(format!("invalid --resume batch_id '{resume_id}': {err}"));
        }
        _scheduler_lock = match acquire_scheduler(resume_id) {
            Ok(lock) => lock,
            Err(code) => return code,
        };
        let mut cp = match get_json::<BatchCheckpoint>(
            cli.port,
            &format!("/local/batches/{resume_id}?progress=true"),
            Duration::from_secs(5),
        )
        .await
        {
            Ok(cp) => cp,
            Err(err) => {
                return batch_error(
                    &cli,
                    classify_http_error(&err, &format!("loading batch checkpoint '{resume_id}'")),
                );
            }
        };
        if cp.status == "cancelled" {
            return invalid(format!("batch '{resume_id}' was cancelled"));
        }
        if cp.batch_id != resume_id
            || !(1..=BATCH_CHECKPOINT_SCHEMA_VERSION).contains(&cp.schema_version)
        {
            return invalid("batch checkpoint id or schema mismatch".into());
        }
        // The progress record and manifest each have their own HTTP budget.
        // A legacy gateway ignores the query and returns an inline manifest.
        let external = cp.manifest_external;
        if external {
            cp.manifest_json = match get_json(
                cli.port,
                &format!("/local/batches/{resume_id}/manifest"),
                Duration::from_secs(10),
            )
            .await
            {
                Ok(value) => Some(value),
                Err(err) => {
                    return batch_error(
                        &cli,
                        classify_http_error(&err, "loading saved batch manifest"),
                    );
                }
            };
            cp.manifest_external = false;
        }
        if cp.schema_version >= 2 && cp.manifest_hash != cp.saved_manifest_hash() {
            return invalid("saved batch manifest does not match its checkpoint hash".into());
        }
        cp.schema_version = BATCH_CHECKPOINT_SCHEMA_VERSION;
        let manifest_val = match cp.manifest_json.take() {
            Some(v) => v,
            None => {
                return invalid(format!(
                    "batch checkpoint '{resume_id}' does not contain a saved manifest"
                ));
            }
        };
        let manifest: BatchManifest = match serde_json::from_value(manifest_val) {
            Ok(m) => m,
            Err(err) => {
                return invalid(format!(
                    "batch checkpoint '{resume_id}' has invalid saved manifest: {err}"
                ));
            }
        };
        let effective_max_parallel = cli
            .max_parallel
            .unwrap_or_else(|| cp.max_parallel.max(DEFAULT_MAX_PARALLEL));
        if !(1..=MAX_PARALLEL_LIMIT).contains(&effective_max_parallel) {
            return invalid(format!(
                "max_parallel must be between 1 and {MAX_PARALLEL_LIMIT}"
            ));
        }
        // The saved manifest carries the original isolation contract, including for
        // v1 checkpoints that did not explicitly inline the per-task settings.
        let original_parallel = manifest.max_parallel.unwrap_or(1).max(cp.max_parallel);
        let mut plan = match validate_and_plan_manifest(
            manifest,
            Some(original_parallel.max(effective_max_parallel)),
            cli.base_ref.as_deref(),
            cli.export_patch_only,
            cli.share_cargo_target,
            cli.stop_on_error,
            Path::new("."),
            0,
        ) {
            Ok(p) => p,
            Err(msg) => return invalid(msg),
        };
        plan.max_parallel = effective_max_parallel;
        plan.batch_id = cp.batch_id.clone();
        if cp.items.len() != plan.tasks.len()
            || cp
                .items
                .iter()
                .zip(&plan.tasks)
                .any(|(item, task)| item.index != task.index || item.id != task.id)
        {
            return invalid("checkpoint items do not match the manifest".into());
        }
        cp.manifest_json =
            Some(serde_json::to_value(&plan.inlined_manifest).expect("batch manifest"));
        if external && cp.saved_manifest_hash() == cp.manifest_hash {
            cp.manifest_json = None;
        }
        if let Some(until) = cp.cooldown_until_unix.filter(|until| *until > unix_now()) {
            let mut err = DelegateError::new(
                DelegateErrorKind::RateLimited,
                format!("batch '{resume_id}' is still cooling down"),
            );
            err.retry_after_sec = Some(until.saturating_sub(unix_now()));
            return batch_error(&cli, err);
        }

        // Check cooldown if paused due to rate limit.
        if cp.paused_reason.as_deref() == Some("rate_limited")
            && let Ok(cooldowns) = get_json::<BTreeMap<String, u64>>(
                cli.port,
                "/local/models/cooldowns",
                Duration::from_secs(4),
            )
            .await
            && let Some(&retry_sec) = cooldowns.get("*")
            && retry_sec > 0
        {
            let mut err = DelegateError::new(
                DelegateErrorKind::RateLimited,
                format!(
                    "batch '{}' is still under global rate-limit cooldown ({retry_sec}s remaining)",
                    cp.batch_id
                ),
            );
            err.retry_after_sec = Some(retry_sec);
            return batch_error(&cli, err);
        }

        // Reconcile existing checkpoint items with strict fail-closed non-replay guarantees.
        let precompleted_map = reconcile_resume_checkpoint(cli.port, &plan, &mut cp).await;

        cp.max_parallel = plan.max_parallel;
        cp.cooldown_until_unix = None;
        cp.retry_after_sec = None;
        cp.paused_reason = None;
        cp.status = "running".into();
        cp.resume_history.push(Utc::now().to_rfc3339());
        let dir = cp
            .workspace_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        (plan, dir, cp, precompleted_map)
    } else {
        let batch_file = cli.batch_file.as_ref().expect("checked batch_file");
        let raw = match read_input(batch_file, BATCH_BYTES) {
            Ok(s) => s,
            Err(err) => {
                return invalid(format!(
                    "failed to read batch file {}: {err}",
                    batch_file.display()
                ));
            }
        };
        let manifest: BatchManifest = match serde_json::from_str(&raw) {
            Ok(m) => m,
            Err(err) => return invalid(format!("invalid batch manifest JSON: {err}")),
        };
        let input_bytes = raw.len();
        drop(raw);
        let manifest_dir = batch_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let plan = match validate_and_plan_manifest(
            manifest,
            cli.max_parallel,
            cli.base_ref.as_deref(),
            cli.export_patch_only,
            cli.share_cargo_target,
            cli.stop_on_error,
            &manifest_dir,
            input_bytes,
        ) {
            Ok(p) => p,
            Err(msg) => return invalid(msg),
        };
        let now = Utc::now().to_rfc3339();
        _scheduler_lock = match acquire_scheduler(&plan.batch_id) {
            Ok(lock) => lock,
            Err(code) => return code,
        };
        let manifest_value = serde_json::to_value(&plan.inlined_manifest).ok();
        let cp_items = plan
            .tasks
            .iter()
            .map(|t| BatchCheckpointItem {
                id: t.id.clone(),
                index: t.index,
                status: "queued".into(),
                send_phase: "not_sent".into(),
                updated_at: now.clone(),
                ..Default::default()
            })
            .collect();
        let cp = BatchCheckpoint {
            schema_version: BATCH_CHECKPOINT_SCHEMA_VERSION,
            batch_id: plan.batch_id.clone(),
            status: "running".into(),
            max_parallel: plan.max_parallel,
            base_head: None,
            workspace_root: None,
            manifest_json: manifest_value,
            created_at: now.clone(),
            updated_at: now,
            paused_reason: None,
            cooldown_until_unix: None,
            retry_after_sec: None,
            report_path: None,
            resume_history: Vec::new(),
            items: cp_items,
            ..Default::default()
        };
        (plan, manifest_dir, cp, HashMap::new())
    };

    // Gateway health preflight.
    let health_res =
        get_json::<BatchHealthResponse>(cli.port, "/health", Duration::from_secs(2)).await;
    if plan.swarm {
        let health = match health_res {
            Ok(ref h) if h.delegate == Some(true) => h,
            Ok(_) => {
                return batch_error(
                    &cli,
                    DelegateError::new(
                        DelegateErrorKind::GatewayUnreachable,
                        "gateway delegate mode is disabled; restart gateway with --enable-delegate",
                    ),
                );
            }
            Err(err) => {
                return batch_error(
                    &cli,
                    classify_http_error(&err, "probing gateway /health for concurrent batch"),
                );
            }
        };
        if health.legacy_lease_active == Some(true) {
            return batch_error(
                &cli,
                DelegateError::new(
                    DelegateErrorKind::WorkspaceConflict,
                    "cannot start concurrent batch while a legacy single-task isolation lease is active",
                ),
            );
        }
    }
    let health_root = health_res.ok().and_then(|h| h.root).map(PathBuf::from);
    if let Err(message) =
        validate_batch_context_files(&mut plan, &manifest_dir, health_root.as_deref())
    {
        return invalid(message);
    }
    let mut report_workspace_root = checkpoint
        .workspace_root
        .clone()
        .or_else(|| {
            plan.tasks
                .first()
                .filter(|_| plan.swarm)
                .and_then(|task| task.item.workspace.clone())
        })
        .or_else(|| plan.defaults.workspace.clone())
        .or_else(|| health_root.clone());
    if plan.swarm
        && let Some(root) = &report_workspace_root
    {
        let original = match fs::canonicalize(root) {
            Ok(root) => strip_verbatim_prefix(root),
            Err(e) => return invalid(format!("cannot resolve batch workspace: {e}")),
        };
        for task in &mut plan.tasks {
            task.item.workspace = Some(original.clone());
        }
        if health_root
            .as_ref()
            .and_then(|root| fs::canonicalize(root).ok())
            .map(strip_verbatim_prefix)
            .as_ref()
            != Some(&original)
        {
            return batch_error(
                &cli,
                DelegateError::new(
                    DelegateErrorKind::WorkspaceConflict,
                    "gateway workspace differs from the batch workspace",
                ),
            );
        }
        report_workspace_root = Some(original);
    }
    if checkpoint.workspace_root.is_none() {
        checkpoint.workspace_root = report_workspace_root.clone();
    }

    // Resolve one pinned shared base_head before dispatching any worker when isolation is used.
    let pinned_base_head: Option<String> = if let Some(ref existing) = checkpoint.base_head {
        Some(existing.clone())
    } else if plan.needs_base_head {
        let git_root = report_workspace_root
            .as_deref()
            .unwrap_or_else(|| Path::new("."));
        match resolve_pinned_base_head(git_root, &plan.base_ref).await {
            Ok(sha) => {
                checkpoint.base_head = Some(sha.clone());
                Some(sha)
            }
            Err(msg) => return invalid(msg),
        }
    } else {
        None
    };

    checkpoint.scheduler_pid = Some(std::process::id());
    checkpoint.scheduler_identity = process_identity(std::process::id());
    checkpoint.scheduler_id = Some(new_managed_id());
    // A successful initial save reserves the batch id on the gateway.
    let mut checkpoint_path: Option<String> =
        match persist_checkpoint(cli.port, &mut checkpoint).await {
            Ok(path) => path,
            Err(err) => {
                return batch_error(
                    &cli,
                    classify_http_error(&err, "persisting initial batch checkpoint"),
                );
            }
        };

    let default_models = plan
        .defaults
        .web_model
        .clone()
        .map(|m| parse_web_model_candidates(&m.into_vec()))
        .unwrap_or_default();
    let environment_models = super::environment_web_models();
    let environment_ui_mode = std::env::var("GEMLATCH_UI_MODE").ok();
    let default_review_models = plan
        .defaults
        .review_model
        .clone()
        .map(|m| parse_web_model_candidates(&m.into_vec()))
        .unwrap_or_default();

    let legacy_serial = !plan.swarm && !is_resume && !plan.has_dag_or_isolation;
    let (items_out, error_codes, paused_reason, cancelled_by_user) = {
        enum SlotState {
            Pending,
            Running,
            Done(Box<BatchItemCompact>),
        }

        struct WorkerJoinOutput {
            idx: usize,
            outcome: Result<DelegateReport, DelegateError>,
            elapsed_ms: u64,
            queue_wait_ms: u64,
            prompt_truncated_bytes: usize,
            model_source: String,
        }

        let n = plan.tasks.len();
        let mut states: Vec<SlotState> = (0..n)
            .map(|idx| match precompleted.remove(&idx) {
                Some(item) => SlotState::Done(Box::new(item)),
                None => SlotState::Pending,
            })
            .collect();
        let mut error_codes: Vec<i32> = Vec::new();
        for state in &states {
            if let SlotState::Done(item) = state
                && item.exit_code != EXIT_COMPLETED
                && item.status != "skipped"
            {
                error_codes.push(item.exit_code);
            }
        }

        let cancel_token = CancellationToken::new();
        let dispatch_paused = CancellationToken::new();
        let mut cancelled_by_user = false;
        let mut paused_reason: Option<String> = None;
        let mut stop_launching_reason: Option<String> = None;
        let mut active_groups: HashSet<String> = HashSet::new();
        let mut join_set: LocalJoinSet<WorkerJoinOutput> = LocalJoinSet::new();

        loop {
            // Propagate dependency failures to pending tasks (fixed-point for chains).
            let mut propagated = true;
            while propagated {
                propagated = false;
                for idx in 0..n {
                    if !matches!(states[idx], SlotState::Pending) {
                        continue;
                    }
                    let failed_dep = plan.tasks[idx].dep_indices.iter().find_map(|&dep_idx| {
                        match &states[dep_idx] {
                            SlotState::Done(dep_item)
                                if dep_item.exit_code != EXIT_COMPLETED
                                    || dep_item.status == "skipped" =>
                            {
                                Some(plan.tasks[dep_idx].id.clone())
                            }
                            _ => None,
                        }
                    });
                    if let Some(dep_id) = failed_dep {
                        let reason =
                            format!("Skipped because dependency '{dep_id}' did not succeed");
                        let compact = skipped_item(plan.tasks[idx].id.clone(), idx, reason);
                        if let Some(cp_item) = checkpoint.items.get_mut(idx) {
                            update_checkpoint_item_from_compact(cp_item, &compact, None, None);
                        }
                        states[idx] = SlotState::Done(Box::new(compact));
                        propagated = true;
                    }
                }
            }

            // Launch runnable tasks up to max_parallel.
            if !dispatch_paused.is_cancelled()
                && paused_reason.is_none()
                && stop_launching_reason.is_none()
                && !cancelled_by_user
            {
                let slots = plan.max_parallel - join_set.len();
                let mut ready = Vec::with_capacity(slots);
                for (idx, task) in plan.tasks.iter().enumerate() {
                    if ready.len() == slots {
                        break;
                    }
                    if !matches!(states[idx], SlotState::Pending)
                        || task
                            .exclusive_group
                            .as_ref()
                            .is_some_and(|g| active_groups.contains(g))
                        || !task.dep_indices.iter().all(|&dep| {
                            matches!(&states[dep], SlotState::Done(item)
                                if item.exit_code == EXIT_COMPLETED && item.status != "skipped")
                        })
                    {
                        continue;
                    }
                    ready.push(idx);
                    states[idx] = SlotState::Running;
                    if let Some(ref group) = task.exclusive_group {
                        active_groups.insert(group.clone());
                    }
                    if let Some(cp_item) = checkpoint.items.get_mut(idx) {
                        cp_item.status = "preparing".into();
                        cp_item.send_phase = "not_sent".into();
                        cp_item.updated_at = Utc::now().to_rfc3339();
                    }
                }
                // Reserve the entire wave atomically before polling any new worker.
                // Workers still checkpoint their individual send transitions.
                if !ready.is_empty() {
                    match persist_checkpoint(cli.port, &mut checkpoint).await {
                        Ok(_) if checkpoint.status == "cancelled" => {
                            cancelled_by_user = true;
                            cancel_token.cancel();
                            ready.clear();
                        }
                        Ok(path) => checkpoint_path = path,
                        Err(err) => {
                            eprintln!("batch checkpoint before dispatch failed: {err}");
                            paused_reason = Some("gateway_unreachable".to_owned());
                            error_codes.push(EXIT_GATEWAY_UNREACHABLE);
                            dispatch_paused.cancel();
                            ready.clear();
                        }
                    }
                }
                for idx in ready {
                    let task = &plan.tasks[idx];
                    let (mut item_opts, prompt_truncated_bytes, model_source) =
                        build_item_delegate_options(
                            task,
                            &plan,
                            &cli,
                            &manifest_dir,
                            &default_models,
                            &default_review_models,
                            &environment_models,
                            environment_ui_mode.as_deref(),
                            pinned_base_head.as_deref(),
                            Some(cancel_token.child_token()),
                        );
                    item_opts.dispatch_paused = Some(dispatch_paused.clone());
                    let is_managed = item_opts.managed.is_some();
                    let queue_wait_ms = started.elapsed().as_millis() as u64;
                    join_set.spawn(async move {
                        let item_started = Instant::now();
                        let outcome = if item_opts.backend == DelegateBackend::Api {
                            Box::pin(super::api_worker::execute_api_delegate(item_opts)).await
                        } else if is_managed {
                            Box::pin(run_managed_foreground(item_opts)).await
                        } else {
                            Box::pin(execute_delegate_internal(item_opts)).await
                        };
                        WorkerJoinOutput {
                            idx,
                            outcome,
                            elapsed_ms: item_started.elapsed().as_millis() as u64,
                            queue_wait_ms,
                            prompt_truncated_bytes,
                            model_source,
                        }
                    });
                }
            }

            if join_set.is_empty() {
                break;
            }

            let joined = tokio::select! {
                res = join_set.join_next() => res,
                _ = tokio::signal::ctrl_c(), if !cancelled_by_user => {
                    cancelled_by_user = true;
                    cancel_token.cancel();
                    checkpoint.status = "cancelled".into();
                    if let Err(error) = persist_checkpoint(cli.port, &mut checkpoint).await {
                        eprintln!("could not persist cancellation: {error}");
                    }
                    continue;
                }
            };
            let Some(WorkerJoinOutput {
                idx,
                outcome,
                elapsed_ms,
                queue_wait_ms,
                prompt_truncated_bytes,
                model_source,
            }) = joined
            else {
                break;
            };
            let task = &plan.tasks[idx];
            if let Some(ref group) = task.exclusive_group {
                active_groups.remove(group);
            }
            let (compact, retained_path) = match outcome {
                Ok(mut rep) => {
                    let retained = rep
                        .isolation
                        .as_ref()
                        .and_then(|i| i.retained_worktree.clone());
                    rep.metrics.queue_wait_ms = queue_wait_ms;
                    rep.metrics.total_ms = rep.metrics.total_ms.saturating_add(queue_wait_ms);
                    (
                        item_from_report(
                            task.id.clone(),
                            idx,
                            &rep,
                            prompt_truncated_bytes,
                            model_source,
                        ),
                        retained,
                    )
                }
                Err(err) => {
                    let mut item = item_from_error(
                        task.id.clone(),
                        idx,
                        &err,
                        elapsed_ms,
                        prompt_truncated_bytes,
                        model_source,
                    );
                    item.metrics.queue_wait_ms = queue_wait_ms;
                    item.metrics.total_ms = item.metrics.total_ms.saturating_add(queue_wait_ms);
                    (item, None)
                }
            };
            if dispatch_paused.is_cancelled()
                && compact.send_phase.as_deref() == Some("not_sent")
                && compact.retained_worktree.is_none()
                && compact.exit_code == EXIT_WORKSPACE_CONFLICT
            {
                states[idx] = SlotState::Pending;
                continue;
            }
            let code = compact.exit_code;
            if code != EXIT_COMPLETED {
                error_codes.push(code);
                if is_blocking_batch_exit(code) {
                    dispatch_paused.cancel();
                    checkpoint.status = "paused".into();
                    if paused_reason.is_none() {
                        let reason = exit_reason_for_code(code).to_owned();
                        paused_reason = Some(reason.clone());
                        checkpoint.paused_reason = Some(reason);
                    }
                    if let Some(retry) = compact.retry_after_sec {
                        checkpoint.retry_after_sec = Some(
                            checkpoint
                                .retry_after_sec
                                .map_or(retry, |prev| prev.max(retry)),
                        );
                        let until = unix_now().saturating_add(retry);
                        checkpoint.cooldown_until_unix = Some(
                            checkpoint
                                .cooldown_until_unix
                                .unwrap_or_default()
                                .max(until),
                        );
                    }
                } else {
                    let should_stop = task.item.continue_on_error == Some(false)
                        || (task.item.continue_on_error.is_none() && plan.stop_on_error);
                    if should_stop && stop_launching_reason.is_none() {
                        stop_launching_reason = Some(format!(
                            "Aborted after '{}' exited with {code} ({})",
                            task.id, compact.exit_reason
                        ));
                    }
                }
            }
            if let Some(cp_item) = checkpoint.items.get_mut(idx) {
                update_checkpoint_item_from_compact(cp_item, &compact, None, retained_path);
            }
            states[idx] = SlotState::Done(Box::new(compact));
            match persist_checkpoint(cli.port, &mut checkpoint).await {
                Ok(_) if checkpoint.status == "cancelled" => {
                    cancelled_by_user = true;
                    cancel_token.cancel();
                }
                Ok(path) => checkpoint_path = path,
                Err(err) => {
                    eprintln!("batch result checkpoint failed: {err}");
                    paused_reason.get_or_insert_with(|| "gateway_unreachable".to_owned());
                    error_codes.push(EXIT_GATEWAY_UNREACHABLE);
                    dispatch_paused.cancel();
                }
            }
        }

        if dispatch_paused.is_cancelled() && paused_reason.is_none() && !cancelled_by_user {
            paused_reason = Some("dispatch_paused".into());
            if error_codes.is_empty() {
                error_codes.push(EXIT_NEEDS_HUMAN);
            }
        }
        // Finalize any remaining Pending or unexpectedly Running items as skipped.
        let mut items_out: Vec<BatchItemCompact> = Vec::with_capacity(n);
        for (idx, state) in states.into_iter().enumerate() {
            match state {
                SlotState::Done(item) => items_out.push(*item),
                SlotState::Pending | SlotState::Running => {
                    let reason = if cancelled_by_user {
                        "Cancelled by user".to_owned()
                    } else if let Some(ref pr) = paused_reason {
                        format!("Paused due to {pr}")
                    } else if let Some(ref sr) = stop_launching_reason {
                        sr.clone()
                    } else {
                        "Skipped (dependencies unsatisfied)".to_owned()
                    };
                    let compact = skipped_item(plan.tasks[idx].id.clone(), idx, reason);
                    let cp_status = if paused_reason.is_some() {
                        Some("paused")
                    } else {
                        Some("skipped")
                    };
                    if let Some(cp_item) = checkpoint.items.get_mut(idx) {
                        update_checkpoint_item_from_compact(cp_item, &compact, cp_status, None);
                    }
                    items_out.push(compact);
                }
            }
        }
        if cancelled_by_user {
            paused_reason = None;
            error_codes = vec![EXIT_CANCELLED];
        } else if legacy_serial {
            paused_reason = None;
        }
        (items_out, error_codes, paused_reason, cancelled_by_user)
    };

    let total = items_out.len();
    let succeeded = items_out
        .iter()
        .filter(|i| i.exit_code == EXIT_COMPLETED && i.status != "skipped")
        .count();
    let skipped = items_out.iter().filter(|i| i.status == "skipped").count();
    let failed = total.saturating_sub(succeeded + skipped);
    let mut batch_exit_code = aggregate_batch_exit_code(&error_codes);
    let batch_status = if cancelled_by_user {
        "cancelled".to_owned()
    } else if batch_exit_code == EXIT_COMPLETED && skipped == 0 {
        "completed".to_owned()
    } else if paused_reason.is_some() {
        "paused".to_owned()
    } else if plan.swarm && succeeded > 0 && (failed > 0 || skipped > 0) {
        "partial".to_owned()
    } else if skipped > 0 {
        "aborted".to_owned()
    } else {
        "failed".to_owned()
    };

    let retry_after_sec = items_out
        .iter()
        .filter_map(|item| item.retry_after_sec)
        .max();
    checkpoint.status = batch_status.clone();
    checkpoint.paused_reason = paused_reason.clone();
    checkpoint.retry_after_sec = retry_after_sec;
    match persist_checkpoint(cli.port, &mut checkpoint).await {
        Ok(path) => checkpoint_path = path,
        Err(err) => {
            eprintln!("final batch checkpoint failed: {err}");
            if !cancelled_by_user {
                checkpoint.status = "paused".into();
                checkpoint
                    .paused_reason
                    .get_or_insert_with(|| "gateway_unreachable".into());
                batch_exit_code =
                    aggregate_batch_exit_code(&[batch_exit_code, EXIT_GATEWAY_UNREACHABLE]);
            }
        }
    }
    if checkpoint.status == "cancelled" {
        batch_exit_code = EXIT_CANCELLED;
    }
    let batch_status = checkpoint.status.clone();
    let paused_reason = checkpoint.paused_reason.clone();
    let batch_exit_reason = exit_reason_for_code(batch_exit_code).to_owned();
    let mut metrics = BatchMetrics::default();
    for item in &items_out {
        metrics.add(&item.metrics);
    }
    let elapsed_ms = started.elapsed().as_millis() as u64;
    metrics.wall_total_ms = elapsed_ms;
    let mut report = BatchDelegateReport {
        batch_id: plan.batch_id,
        status: batch_status,
        exit_code: batch_exit_code,
        exit_reason: batch_exit_reason,
        total,
        succeeded,
        failed,
        skipped,
        duration_ms: elapsed_ms,
        max_parallel: plan.max_parallel,
        base_head: pinned_base_head,
        paused_reason,
        checkpoint_path,
        report_path: None,
        retry_after_sec,
        items: items_out,
        report_error: None,
        metrics,
    };
    write_batch_report(
        &mut report,
        report_workspace_root.as_deref(),
        cli.report_path.as_deref(),
    );
    if report.report_path.is_some() {
        checkpoint.report_path = report.report_path.clone();
        match persist_checkpoint(cli.port, &mut checkpoint).await {
            Ok(path) => report.checkpoint_path = path,
            Err(e) => eprintln!("could not record batch report path: {e}"),
        }
    }

    match cli.format {
        OutputFormat::Json => {
            println!(
                "{}",
                serialize_bounded_batch_json(&report, cli.max_stdout_bytes - 1)
            );
        }
        OutputFormat::Markdown => {
            let mut out = format!(
                "## GemLatch Batch Report (`{}`)\n- **Status**: `{}` (exit={} `{}`)\n- **Counts**: {}/{} succeeded, {} failed, {} skipped\n",
                report.batch_id,
                report.status,
                report.exit_code,
                report.exit_reason,
                report.succeeded,
                report.total,
                report.failed,
                report.skipped
            );
            if report.max_parallel > 1 {
                out.push_str(&format!("- **Max Parallel**: `{}`\n", report.max_parallel));
            }
            if let Some(ref base) = report.base_head {
                out.push_str(&format!("- **Base Head**: `{base}`\n"));
            }
            if let Some(ref paused) = report.paused_reason {
                out.push_str(&format!("- **Paused Reason**: `{paused}`\n"));
            }
            if let Some(ref cp_path) = report.checkpoint_path {
                out.push_str(&format!("- **Checkpoint**: `{cp_path}`\n"));
            }
            if let Some(ref path) = report.report_path {
                out.push_str(&format!("- **Full Report**: `{path}`\n"));
            }
            for item in &report.items {
                out.push_str(&format!(
                    "- **{}** (`{}`): exit={} `{}` ({}ms)\n",
                    item.id, item.index, item.exit_code, item.exit_reason, item.duration_ms
                ));
            }
            println!(
                "{}",
                truncate_utf8(&out, cli.max_stdout_bytes - 1, "\n[truncated]")
            );
        }
    }

    batch_exit_code
}
