use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::sync::watch;

use crate::guard::truncate_utf8;
use crate::redact::{Redactor, TextKind};
use crate::runtime_state::ManagedTaskRequest;
use crate::sandbox::{SandboxError, SandboxPath};
use crate::write_fence::WriteFence;

const TASKS_PATH: &str = ".mcp-trash/tasks.json";
const MAX_TASK_HISTORY: usize = 20;
const DEFAULT_STALE_TASK_SEC: u64 = 180;

pub fn parse_stale_task_sec(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_STALE_TASK_SEC)
}

fn configured_stale_task_sec() -> u64 {
    parse_stale_task_sec(std::env::var("GEMLATCH_STALE_TASK_SEC").ok().as_deref())
}
const MAX_RECENT_TOOLS: usize = 16;
const MAX_REPORT_SUMMARY_BYTES: usize = 8 * 1024;
const MAX_PROMPT_BYTES: usize = 64 * 1024;
pub const DEFAULT_ACCEPTANCE_TIMEOUT_SEC: u64 = 180;
pub const MAX_ACCEPTANCE_TIMEOUT_SEC: u64 = 600;
pub const DEFAULT_MAX_ACCEPTANCE_RETRIES: u32 = 3;
pub const MAX_ACCEPTANCE_RETRIES_LIMIT: u32 = 10;

fn default_acceptance_timeout_sec() -> u64 {
    DEFAULT_ACCEPTANCE_TIMEOUT_SEC
}

fn default_max_acceptance_retries() -> u32 {
    DEFAULT_MAX_ACCEPTANCE_RETRIES
}

#[derive(Debug, Error)]
pub enum TaskBusError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("task storage must not be a symbolic link: {0}")]
    UnsafeStorage(PathBuf),
    #[error("an active task is already running: {0}")]
    Conflict(String),
    #[error("task not found: {0}")]
    NotFound(String),
    #[error("invalid task request: {0}")]
    InvalidInput(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Pending,
    Claimed,
    Running,
    Completed,
    Failed,
    NeedsInput,
    CompletedUnreported,
    NeedsHuman,
    Cancelled,
    TimedOut,
    RateLimited,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Claimed | Self::Running)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReportStatus {
    Completed,
    Failed,
    NeedsInput,
}

impl From<ReportStatus> for TaskStatus {
    fn from(value: ReportStatus) -> Self {
        match value {
            ReportStatus::Completed => TaskStatus::Completed,
            ReportStatus::Failed => TaskStatus::Failed,
            ReportStatus::NeedsInput => TaskStatus::NeedsInput,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum TaskTemplate {
    Recon,
    Build,
    Test,
    Review,
    Ops,
}

impl TaskTemplate {
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Recon | Self::Review | Self::Ops)
    }

    pub fn instructions(self) -> &'static str {
        match self {
            Self::Recon => {
                "TEMPLATE [recon]: Strictly read-only (do NOT write files or run mutating commands; avoid Allow prompts). Return exact file_path:line_number references, key symbol signatures, call chains, and risk points."
            }
            Self::Build => {
                "TEMPLATE [build]: Read all relevant files first, then batch edits into minimal (1-2) multi-file safe_patch calls. Stay strictly within directory boundaries; do NOT run git commit/push. Ensure acceptance commands pass before submitting and populate risk_points."
            }
            Self::Test => {
                "TEMPLATE [test]: Focus on test coverage, edge cases, and deterministic tests. Batch test file writes; do NOT weaken assertions or alter unrelated production logic."
            }
            Self::Review => {
                "TEMPLATE [review]: Strictly read-only review using git_diff/batch_read/code_search. Categorize findings as BLOCKER / WARNING / NIT and conclude with APPROVE or CHANGES_REQUESTED."
            }
            Self::Ops => {
                "TEMPLATE [ops]: Strictly read-only local/Homelab incident triage (do NOT modify files or run mutating commands). Inspect preloaded ops_snapshot and read-only scoped_exec presets only. Return: (1) Symptom & Scope, (2) Confirmed Evidence (exact preset/log lines), (3) Ranked Root-Cause Hypotheses, and (4) Safe Manual Verification/Remediation Commands for the operator."
            }
        }
    }
}

pub(crate) fn result_delimiters(nonce: &str) -> (String, String) {
    (
        format!("[[[GL_RESULT_{nonce}]]]"),
        format!("[[[END_GL_RESULT_{nonce}]]]"),
    )
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceCommandResult {
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub output_tail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceAttempt {
    pub attempt: u32,
    pub timestamp: String,
    pub passed: bool,
    pub total_duration_ms: u64,
    pub results: Vec<AcceptanceCommandResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskReport {
    pub status: ReportStatus,
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
    #[serde(default)]
    pub acceptance_passed: Option<bool>,
    pub reported_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_summary: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ReportSubmission {
    pub status: ReportStatus,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    pub blockers: Vec<String>,
    pub questions: Vec<String>,
    pub risk_points: Vec<String>,
    pub acceptance_passed: Option<bool>,
    pub symbol_summary: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AcceptanceRecordInput {
    pub total_duration_ms: u64,
    pub results: Vec<AcceptanceCommandResult>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    pub blockers: Vec<String>,
    pub questions: Vec<String>,
    pub risk_points: Vec<String>,
    pub symbol_summary: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub mode: String,
    pub status: TaskStatus,
    pub prompt: String,
    #[serde(default)]
    pub prompt_redactions: usize,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default = "default_acceptance_timeout_sec")]
    pub acceptance_timeout_sec: u64,
    #[serde(default = "default_max_acceptance_retries")]
    pub max_acceptance_retries: u32,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default)]
    pub acceptance_history: Vec<AcceptanceAttempt>,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub allowed_write_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_branch: Option<String>,
    #[serde(default)]
    pub managed: bool,
    pub review_feedback: Option<String>,
    pub base_head: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    pub created_at: String,
    pub claimed_at: Option<String>,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub report: Option<TaskReport>,
    #[serde(default)]
    pub seq: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitTaskRequest {
    pub prompt: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default)]
    pub acceptance_timeout_sec: Option<u64>,
    #[serde(default)]
    pub max_acceptance_retries: Option<u32>,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub allowed_write_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    #[serde(default)]
    pub managed: Option<ManagedTaskRequest>,
    #[serde(default)]
    pub lease_owner: Option<String>,
    #[serde(default)]
    pub workspace_root: Option<PathBuf>,
    #[serde(default)]
    pub review_feedback: Option<String>,
    #[serde(default)]
    pub base_head: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelTaskRequest {
    #[serde(default)]
    pub abort_inflight: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinalizeTaskRequest {
    pub status: TaskStatus,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
    #[serde(default)]
    pub abort_inflight: bool,
    #[serde(default)]
    pub approval_card: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolTrace {
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub timestamp: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpHeartbeat {
    pub in_flight_calls: usize,
    pub total_calls_for_task: u64,
    pub last_tool_name: Option<String>,
    pub last_activity_at: Option<String>,
    pub recent_tools: Vec<ToolTrace>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub task: TaskRecord,
    pub mcp_heartbeat: McpHeartbeat,
    pub seq: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct TaskStoreData {
    tasks: Vec<TaskRecord>,
}

struct BusState {
    data: TaskStoreData,
    heartbeat: McpHeartbeat,
    seq: u64,
}

pub struct TaskBus {
    sandbox: SandboxPath,
    state: Mutex<BusState>,
    notify_tx: watch::Sender<u64>,
    redactor: RwLock<Arc<Redactor>>,
    global_storage: Option<PathBuf>,
}

impl TaskBus {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, TaskBusError> {
        let sandbox = SandboxPath::new(root)?;
        let path = storage_path(&sandbox)?;
        let mut data = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<TaskStoreData>(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => TaskStoreData::default(),
            Err(error) => return Err(error.into()),
        };
        let excess = data.tasks.len().saturating_sub(MAX_TASK_HISTORY);
        data.tasks.drain(..excess);
        let initial_seq = data.tasks.iter().map(|task| task.seq).max().unwrap_or(0);
        let (notify_tx, _) = watch::channel(initial_seq);
        Ok(Self {
            sandbox,
            state: Mutex::new(BusState {
                data,
                heartbeat: McpHeartbeat::default(),
                seq: initial_seq,
            }),
            notify_tx,
            redactor: RwLock::new(Arc::new(Redactor::default())),
            global_storage: None,
        })
    }

    /// Opens the gateway store, using pre-upgrade workspace history on first use.
    pub fn with_global_storage(mut self, path: PathBuf) -> Result<Self, TaskBusError> {
        if let Some(data) = read_store(&path)? {
            let guard = self.state.get_mut().expect("task bus mutex poisoned");
            guard.data = data;
            guard.seq = guard.data.tasks.iter().map(|t| t.seq).max().unwrap_or(0);
            self.notify_tx.send_replace(guard.seq);
        }
        self.global_storage = Some(path);
        Ok(self)
    }

    pub fn with_unrestricted(mut self, enabled: bool) -> Self {
        self.sandbox = self.sandbox.clone().with_unrestricted(enabled);
        self
    }

    pub fn with_redactor(self, redactor: Arc<Redactor>) -> Self {
        self.set_redactor(redactor);
        self
    }

    pub fn set_redactor(&self, redactor: Arc<Redactor>) {
        *self.redactor.write().expect("task redaction lock poisoned") = redactor;
    }

    fn redactor(&self) -> Arc<Redactor> {
        self.redactor
            .read()
            .expect("task redaction lock poisoned")
            .clone()
    }

    pub fn active_write_fence(&self) -> Result<WriteFence, TaskBusError> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        match guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| !task.status.is_terminal())
        {
            Some(task) => task_write_fence(&task.allowed_write_globs, &task.forbidden_paths),
            None => Ok(WriteFence::default()),
        }
    }

    pub(crate) fn can_mutate_isolation(&self, branch: &str) -> bool {
        self.state
            .lock()
            .expect("task bus mutex poisoned")
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| !task.status.is_terminal())
            .is_some_and(|task| {
                task.isolation_branch.as_deref() == Some(branch)
                    && !task.template.is_some_and(TaskTemplate::is_read_only)
            })
    }

    fn report_summary(&self, text: &str) -> String {
        let (safe, _) = self.redactor().redact_counted(TextKind::Source, text);
        truncate_utf8(&safe, MAX_REPORT_SUMMARY_BYTES, "\n[summary truncated]")
    }

    fn persist(&self, data: &TaskStoreData) -> Result<(), TaskBusError> {
        let redactor = self.redactor();
        let mut safe = data.clone();
        for task in &mut safe.tasks {
            Self::redact_task(&redactor, task);
        }
        if let Some(path) = &self.global_storage {
            crate::runtime_state::write_json(path, &safe)?;
            Ok(())
        } else {
            persist_store(&self.sandbox, &safe)
        }
    }

    pub fn submit_task(&self, req: SubmitTaskRequest) -> Result<TaskRecord, TaskBusError> {
        self.submit_task_at(req, &self.sandbox, None, None)
    }

    pub fn submit_task_at(
        &self,
        req: SubmitTaskRequest,
        sandbox: &SandboxPath,
        id: Option<String>,
        isolation_branch: Option<String>,
    ) -> Result<TaskRecord, TaskBusError> {
        task_write_fence(&req.allowed_write_globs, &req.forbidden_paths)?;
        if req.prompt.trim().is_empty() {
            return Err(TaskBusError::InvalidInput(
                "prompt must not be empty".into(),
            ));
        }
        for cmd in &req.acceptance_commands {
            if cmd.trim().is_empty() || cmd.contains('\0') {
                return Err(TaskBusError::InvalidInput(
                    "acceptance_commands must not be empty or contain NUL".into(),
                ));
            }
        }
        if let Some(ref cwd) = req.acceptance_cwd {
            crate::shell::resolve_cwd_with_sandbox(sandbox, Some(cwd)).map_err(|err| {
                TaskBusError::InvalidInput(format!("invalid acceptance_cwd '{cwd}': {err}"))
            })?;
        }
        let acceptance_timeout_sec = match req.acceptance_timeout_sec {
            Some(0) => {
                return Err(TaskBusError::InvalidInput(
                    "acceptance_timeout_sec must be between 1 and 600".into(),
                ));
            }
            Some(sec) => sec.min(MAX_ACCEPTANCE_TIMEOUT_SEC),
            None => DEFAULT_ACCEPTANCE_TIMEOUT_SEC,
        };
        let max_acceptance_retries = match req.max_acceptance_retries {
            Some(n) if !(1..=MAX_ACCEPTANCE_RETRIES_LIMIT).contains(&n) => {
                return Err(TaskBusError::InvalidInput(format!(
                    "max_acceptance_retries must be between 1 and {MAX_ACCEPTANCE_RETRIES_LIMIT}"
                )));
            }
            Some(n) => n,
            None => DEFAULT_MAX_ACCEPTANCE_RETRIES,
        };
        let mode = match req.mode.as_deref().unwrap_or("new") {
            "new" => "new".to_owned(),
            "continue" => "continue".to_owned(),
            other => {
                return Err(TaskBusError::InvalidInput(format!(
                    "unsupported mode '{other}'; expected 'new' or 'continue'"
                )));
            }
        };

        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        self.reap_stale_locked(&mut guard, configured_stale_task_sec());
        let mut next_data = guard.data.clone();
        let timestamp = now();
        let mut next_seq = guard.seq;

        if let Some(active) = next_data
            .tasks
            .iter_mut()
            .rev()
            .find(|task| !task.status.is_terminal())
        {
            if !req.force {
                return Err(TaskBusError::Conflict(active.task_id.clone()));
            }
            next_seq = next_seq.saturating_add(1);
            active.status = TaskStatus::Cancelled;
            active.updated_at = timestamp.clone();
            active.completed_at = Some(timestamp.clone());
            active.seq = next_seq;
        }

        next_seq = next_seq.saturating_add(1);
        let (safe_prompt, prompt_redactions) = self
            .redactor()
            .redact_counted(TextKind::Source, &req.prompt);
        let record = TaskRecord {
            task_id: id.unwrap_or_else(generate_task_id),
            mode,
            status: TaskStatus::Pending,
            prompt: truncate_utf8(&safe_prompt, MAX_PROMPT_BYTES, "\n[prompt truncated]"),
            prompt_redactions,
            constraints: req.constraints,
            acceptance_criteria: req.acceptance_criteria,
            acceptance_commands: req.acceptance_commands,
            acceptance_cwd: req.acceptance_cwd,
            acceptance_timeout_sec,
            max_acceptance_retries,
            acceptance_attempts: 0,
            acceptance_history: Vec::new(),
            template: req.template,
            nonce: req
                .template
                .filter(|t| t.is_read_only())
                .map(|_| generate_nonce()),
            context_files: req.context_files,
            allowed_write_globs: req.allowed_write_globs,
            forbidden_paths: req.forbidden_paths,
            isolation_branch,
            managed: req.managed.is_some(),
            review_feedback: req.review_feedback,
            base_head: req.base_head,
            batch_id: req.batch_id,
            batch_index: req.batch_index,
            created_at: timestamp.clone(),
            claimed_at: None,
            updated_at: timestamp,
            completed_at: None,
            report: None,
            seq: next_seq,
        };
        next_data.tasks.push(record.clone());
        let mut excess = next_data
            .tasks
            .iter()
            .filter(|task| !task.managed)
            .count()
            .saturating_sub(MAX_TASK_HISTORY);
        next_data.tasks.retain(|task| {
            if !task.managed && excess > 0 {
                excess -= 1;
                false
            } else {
                true
            }
        });

        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        guard.heartbeat.total_calls_for_task = 0;
        guard.heartbeat.last_tool_name = None;
        guard.heartbeat.last_activity_at = None;
        guard.heartbeat.recent_tools.clear();
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }
    pub fn claim_pending_task(
        &self,
        task_id: Option<&str>,
    ) -> Result<Option<TaskRecord>, TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = match task_id {
            Some(id) => next_data
                .tasks
                .iter()
                .rposition(|task| task.task_id == id && !task.status.is_terminal()),
            None => next_data
                .tasks
                .iter()
                .rposition(|task| !task.status.is_terminal()),
        };
        let Some(index) = index else {
            return Ok(None);
        };
        let task = &mut next_data.tasks[index];
        let pending = task.status == TaskStatus::Pending;
        let needs_nonce =
            task.nonce.is_none() && task.template.is_some_and(TaskTemplate::is_read_only);
        let next_seq = guard.seq.saturating_add(1);
        if pending || needs_nonce {
            let timestamp = now();
            if pending {
                task.status = TaskStatus::Claimed;
                task.claimed_at = Some(timestamp.clone());
            }
            if needs_nonce {
                task.nonce = Some(generate_nonce());
            }
            task.updated_at = timestamp;
            task.seq = next_seq;
        }
        let record = task.clone();
        if pending || needs_nonce {
            self.persist(&next_data)?;
            guard.data = next_data;
            guard.seq = next_seq;
            let _ = self.notify_tx.send(next_seq);
        }
        Ok(Some(record))
    }

    pub fn report_task_done(
        &self,
        task_id: &str,
        submission: ReportSubmission,
    ) -> Result<TaskRecord, TaskBusError> {
        let ReportSubmission {
            status,
            summary,
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed,
            symbol_summary,
        } = submission;
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let target_status: TaskStatus = status.into();
        let current = next_data.tasks[index].status;
        if current == target_status {
            return Ok(next_data.tasks[index].clone());
        }
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = target_status;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        task.report = Some(TaskReport {
            status,
            summary: self.report_summary(&summary),
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed,
            symbol_summary,
            reported_at: timestamp,
        });
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn record_acceptance_pass_and_complete(
        &self,
        task_id: &str,
        input: AcceptanceRecordInput,
    ) -> Result<TaskRecord, TaskBusError> {
        let AcceptanceRecordInput {
            total_duration_ms,
            results,
            summary,
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            symbol_summary,
        } = input;
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if current == TaskStatus::Completed {
            return Ok(next_data.tasks[index].clone());
        }
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.acceptance_attempts = task.acceptance_attempts.saturating_add(1);
        task.acceptance_history.push(AcceptanceAttempt {
            attempt: task.acceptance_attempts,
            timestamp: timestamp.clone(),
            passed: true,
            total_duration_ms,
            results,
        });
        task.status = TaskStatus::Completed;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        task.report = Some(TaskReport {
            status: ReportStatus::Completed,
            summary: self.report_summary(&summary),
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed: Some(true),
            symbol_summary,
            reported_at: timestamp,
        });
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn record_acceptance_failure(
        &self,
        task_id: &str,
        input: AcceptanceRecordInput,
    ) -> Result<(TaskRecord, bool, u32), TaskBusError> {
        let AcceptanceRecordInput {
            total_duration_ms,
            results,
            summary,
            changed_files,
            verification,
            mut blockers,
            questions,
            risk_points,
            symbol_summary,
        } = input;
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.acceptance_attempts = task.acceptance_attempts.saturating_add(1);
        let attempt_num = task.acceptance_attempts;
        let exhausted = attempt_num >= task.max_acceptance_retries;
        let failed_summary: Vec<String> = results
            .iter()
            .filter(|r| !r.passed)
            .map(|r| {
                if r.timed_out {
                    format!("{} (timed out after {}ms)", r.command, r.duration_ms)
                } else {
                    format!("{} (exit={:?})", r.command, r.exit_code)
                }
            })
            .collect();
        task.acceptance_history.push(AcceptanceAttempt {
            attempt: attempt_num,
            timestamp: timestamp.clone(),
            passed: false,
            total_duration_ms,
            results,
        });
        task.updated_at = timestamp.clone();
        task.seq = next_seq;
        if exhausted {
            task.status = TaskStatus::Failed;
            task.completed_at = Some(timestamp.clone());
            blockers.push(format!(
                "Acceptance gate failed {attempt_num}/{} times: {}",
                task.max_acceptance_retries,
                failed_summary.join("; ")
            ));
            task.report = Some(TaskReport {
                status: ReportStatus::Failed,
                summary: self.report_summary(&summary),
                changed_files,
                verification,
                blockers,
                questions,
                risk_points,
                acceptance_passed: Some(false),
                symbol_summary,
                reported_at: timestamp,
            });
        } else if task.status != TaskStatus::Running {
            task.status = TaskStatus::Running;
        }
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok((record, exhausted, attempt_num))
    }

    pub fn cancel_task(&self, task_id: &str) -> Result<TaskRecord, TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        if next_data.tasks[index].status.is_terminal() {
            return Ok(next_data.tasks[index].clone());
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = TaskStatus::Cancelled;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp);
        task.seq = next_seq;
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn finalize_task(
        &self,
        task_id: &str,
        req: FinalizeTaskRequest,
    ) -> Result<TaskRecord, TaskBusError> {
        if !req.status.is_terminal() {
            return Err(TaskBusError::InvalidInput(format!(
                "finalize status must be terminal, got {:?}",
                req.status
            )));
        }
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        // A browser confirmation card can be observed concurrently with an MCP report.
        let approval_override =
            req.approval_card && req.status == TaskStatus::NeedsHuman && current != req.status;
        if current.is_terminal() && !approval_override {
            return Ok(next_data.tasks[index].clone());
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = req.status;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        if req.summary.is_some()
            || !req.changed_files.is_empty()
            || req.verification.is_some()
            || !req.blockers.is_empty()
            || !req.questions.is_empty()
        {
            let report_status = match req.status {
                TaskStatus::Completed | TaskStatus::CompletedUnreported => ReportStatus::Completed,
                TaskStatus::NeedsInput => ReportStatus::NeedsInput,
                _ => ReportStatus::Failed,
            };
            task.report = Some(TaskReport {
                status: report_status,
                summary: self.report_summary(req.summary.as_deref().unwrap_or("")),
                changed_files: req.changed_files,
                verification: req.verification,
                blockers: req.blockers,
                questions: req.questions,
                risk_points: req.risk_points,
                acceptance_passed: None,
                symbol_summary: None,
                reported_at: timestamp,
            });
        }
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn get_task(&self, task_id: &str) -> Result<TaskSnapshot, TaskBusError> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let task = guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| task.task_id == task_id)
            .cloned()
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        Ok(TaskSnapshot {
            task,
            mcp_heartbeat: guard.heartbeat.clone(),
            seq: guard.seq,
        })
    }

    pub fn latest_task(&self) -> Option<TaskSnapshot> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let task = guard.data.tasks.last().cloned()?;
        Some(TaskSnapshot {
            task,
            mcp_heartbeat: guard.heartbeat.clone(),
            seq: guard.seq,
        })
    }

    pub fn public_snapshot(&self, mut snapshot: TaskSnapshot) -> TaskSnapshot {
        Self::redact_task(&self.redactor(), &mut snapshot.task);
        snapshot
    }

    fn redact_task(redactor: &Redactor, task: &mut TaskRecord) {
        task.prompt = redactor.redact(TextKind::Source, &task.prompt);
        redactor.redact_list(TextKind::Source, &mut task.constraints);
        redactor.redact_list(TextKind::Source, &mut task.acceptance_criteria);
        redactor.redact_list(TextKind::Output, &mut task.acceptance_commands);
        redactor.redact_list(TextKind::Source, &mut task.context_files);
        if let Some(feedback) = &mut task.review_feedback {
            *feedback = redactor.redact(TextKind::Source, feedback);
        }
        if let Some(report) = &mut task.report {
            report.summary = redactor.redact(TextKind::Source, &report.summary);
            redactor.redact_list(TextKind::Source, &mut report.changed_files);
            redactor.redact_list(TextKind::Source, &mut report.blockers);
            redactor.redact_list(TextKind::Source, &mut report.questions);
            redactor.redact_list(TextKind::Source, &mut report.risk_points);
            if let Some(value) = &mut report.verification {
                *value = redactor.redact(TextKind::Output, value);
            }
            if let Some(value) = &mut report.symbol_summary {
                *value = redactor.redact(TextKind::Source, value);
            }
        }
        for attempt in &mut task.acceptance_history {
            for result in &mut attempt.results {
                let kind = crate::redact::text_kind_for_command(&result.command);
                result.command = redactor.redact(kind, &result.command);
                result.output_tail = redactor.redact(kind, &result.output_tail);
            }
        }
    }

    pub async fn wait_for_change(
        &self,
        task_id: &str,
        after_seq: u64,
        timeout: Duration,
    ) -> Result<TaskSnapshot, TaskBusError> {
        let mut rx = self.notify_tx.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let snapshot = self.get_task(task_id)?;
            if snapshot.task.status.is_terminal() || snapshot.seq > after_seq {
                return Ok(snapshot);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(snapshot);
            }
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) | Err(_) => return self.get_task(task_id),
            }
        }
    }

    pub fn on_tool_start(&self, tool_name: &str) {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let timestamp = now();
        guard.heartbeat.in_flight_calls = guard.heartbeat.in_flight_calls.saturating_add(1);
        guard.heartbeat.last_tool_name = Some(tool_name.to_owned());
        guard.heartbeat.last_activity_at = Some(timestamp.clone());
        let mut should_notify = false;
        if let Some(index) = guard
            .data
            .tasks
            .iter()
            .rposition(|task| !task.status.is_terminal())
        {
            guard.heartbeat.total_calls_for_task =
                guard.heartbeat.total_calls_for_task.saturating_add(1);
            if guard.data.tasks[index].status == TaskStatus::Claimed
                && tool_name != "get_pending_task"
                && tool_name != "report_task_done"
            {
                let next_seq = guard.seq.saturating_add(1);
                let active = &mut guard.data.tasks[index];
                active.status = TaskStatus::Running;
                active.updated_at = timestamp;
                active.seq = next_seq;
                guard.seq = next_seq;
                // Avoid sync fsync under std::sync::Mutex on Tokio async worker threads.
                should_notify = true;
            }
        }
        if should_notify {
            let _ = self.notify_tx.send(guard.seq);
        }
    }

    pub fn on_tool_finish(&self, tool_name: &str, ok: bool, duration_ms: u64) {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let timestamp = now();
        guard.heartbeat.in_flight_calls = guard.heartbeat.in_flight_calls.saturating_sub(1);
        guard.heartbeat.last_tool_name = Some(tool_name.to_owned());
        guard.heartbeat.last_activity_at = Some(timestamp.clone());
        guard.heartbeat.recent_tools.push(ToolTrace {
            tool: tool_name.to_owned(),
            ok,
            duration_ms,
            timestamp,
        });
        let excess = guard
            .heartbeat
            .recent_tools
            .len()
            .saturating_sub(MAX_RECENT_TOOLS);
        guard.heartbeat.recent_tools.drain(..excess);
    }

    fn reap_stale_locked(&self, guard: &mut BusState, stale_sec: u64) -> Option<String> {
        if stale_sec == 0 || guard.heartbeat.in_flight_calls > 0 {
            return None;
        }
        let heartbeat_ts = guard
            .heartbeat
            .last_activity_at
            .as_deref()
            .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
            .map(|dt| dt.with_timezone(&Utc));
        let active = guard
            .data
            .tasks
            .iter_mut()
            .rev()
            .find(|task| !task.status.is_terminal())?;
        let task_ts = chrono::DateTime::parse_from_rfc3339(&active.updated_at)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))?;
        let latest_ts = match heartbeat_ts {
            Some(hb) if hb > task_ts => hb,
            _ => task_ts,
        };
        let idle_secs = Utc::now().signed_duration_since(latest_ts).num_seconds();
        if idle_secs < stale_sec as i64 {
            return None;
        }
        let reaped_id = active.task_id.clone();
        let timestamp = now();
        guard.seq = guard.seq.saturating_add(1);
        active.status = TaskStatus::TimedOut;
        active.updated_at = timestamp.clone();
        active.completed_at = Some(timestamp);
        active.seq = guard.seq;
        let _ = self.persist(&guard.data);
        self.notify_tx.send_replace(guard.seq);
        eprintln!(
            "[GemLatch] Auto-reaped stale zombie task {reaped_id} (idle {idle_secs}s >= {stale_sec}s, in_flight_calls=0)"
        );
        Some(reaped_id)
    }

    pub fn active_task_id(&self) -> Option<String> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        self.reap_stale_locked(&mut guard, configured_stale_task_sec());
        guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| !task.status.is_terminal())
            .map(|task| task.task_id.clone())
    }

    pub fn in_flight_calls(&self) -> usize {
        self.state
            .lock()
            .expect("task bus mutex poisoned")
            .heartbeat
            .in_flight_calls
    }
}
fn task_write_fence(allowed: &[String], forbidden: &[String]) -> Result<WriteFence, TaskBusError> {
    WriteFence::new(allowed.iter().cloned(), forbidden.iter().cloned())
        .map_err(|error| TaskBusError::InvalidInput(error.to_string()))
}

fn storage_path(sandbox: &SandboxPath) -> Result<PathBuf, TaskBusError> {
    for path in [
        sandbox.root().join(".mcp-trash"),
        sandbox.root().join(TASKS_PATH),
    ] {
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(TaskBusError::UnsafeStorage(path));
        }
    }
    Ok(sandbox.resolve_for_write(TASKS_PATH)?)
}

fn read_store(path: &Path) -> Result<Option<TaskStoreData>, TaskBusError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
        }
        Ok(_) => Err(TaskBusError::UnsafeStorage(path.to_path_buf())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn persist_store(sandbox: &SandboxPath, data: &TaskStoreData) -> Result<(), TaskBusError> {
    let path = storage_path(sandbox)?;
    let parent = path.parent().expect("tasks path has a parent");
    fs::create_dir_all(parent)?;
    let path = storage_path(sandbox)?;
    let mut temporary = NamedTempFile::new_in(path.parent().expect("tasks parent"))?;
    temporary.write_all(&serde_json::to_vec_pretty(data)?)?;
    temporary.as_file().sync_all()?;
    if storage_path(sandbox)? != path {
        return Err(TaskBusError::UnsafeStorage(path));
    }
    temporary.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

fn generate_task_id() -> String {
    let mut bytes = [0u8; 3];
    rand::fill(&mut bytes);
    format!(
        "task_{}_{:02x}{:02x}{:02x}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        bytes[0],
        bytes[1],
        bytes[2]
    )
}

fn generate_nonce() -> String {
    let mut bytes = [0u8; 8];
    rand::fill(&mut bytes);
    format!("{:016x}", u64::from_be_bytes(bytes))
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn sample_req(prompt: &str, force: bool) -> SubmitTaskRequest {
        SubmitTaskRequest {
            prompt: prompt.into(),
            mode: None,
            constraints: vec!["no unwrap".into()],
            acceptance_criteria: vec!["cargo test passes".into()],
            acceptance_commands: vec![],
            acceptance_cwd: None,
            acceptance_timeout_sec: None,
            max_acceptance_retries: None,
            template: None,
            context_files: vec!["src/main.rs".into()],
            allowed_write_globs: vec![],
            forbidden_paths: vec![],
            managed: None,
            lease_owner: None,
            workspace_root: None,
            review_feedback: None,
            base_head: Some("abc1234".into()),
            batch_id: None,
            batch_index: None,
            force,
        }
    }

    #[test]
    fn read_only_result_nonce_is_unique_and_survives_claim_and_reload() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let mut recon = sample_req("Recon", false);
        recon.template = Some(TaskTemplate::Recon);
        let first = bus.submit_task(recon).unwrap();
        let nonce = first.nonce.as_deref().unwrap();
        assert_eq!(nonce.len(), 16);
        assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()));
        let claimed = bus
            .claim_pending_task(Some(&first.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(claimed.nonce, first.nonce);
        let reloaded = TaskBus::load(temp.path()).unwrap();
        let reclaimed = reloaded
            .claim_pending_task(Some(&first.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(reclaimed.nonce, first.nonce);

        let mut review = sample_req("Review", true);
        review.template = Some(TaskTemplate::Review);
        let second = reloaded.submit_task(review).unwrap().nonce.unwrap();
        assert_eq!(second.len(), 16);
        assert_ne!(second, nonce);

        let mut build = sample_req("Build", true);
        build.template = Some(TaskTemplate::Build);
        assert!(reloaded.submit_task(build).unwrap().nonce.is_none());
    }

    #[test]
    fn detected_approval_card_overrides_a_concurrent_completion() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let id = bus.submit_task(sample_req("Build", false)).unwrap().task_id;
        for (request, expected) in [
            (r#"{"status":"completed"}"#, TaskStatus::Completed),
            (r#"{"status":"needs_human"}"#, TaskStatus::Completed),
            (
                r#"{"status":"needs_human","approval_card":true,"summary":"Allow/Deny card"}"#,
                TaskStatus::NeedsHuman,
            ),
            (r#"{"status":"completed"}"#, TaskStatus::NeedsHuman),
        ] {
            let finalized = bus
                .finalize_task(&id, serde_json::from_str(request).unwrap())
                .unwrap();
            assert_eq!(finalized.status, expected);
        }
        assert!(bus.active_task_id().is_none());
    }

    #[tokio::test]
    async fn submit_claim_report_wakes_waiter_immediately() {
        let temp = tempdir().unwrap();
        let bus = Arc::new(TaskBus::load(temp.path()).unwrap());
        let created = bus
            .submit_task(sample_req("Implement feature", false))
            .unwrap();
        assert_eq!(created.status, TaskStatus::Pending);
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(created.task_id.as_str())
        );

        let claimed = bus
            .claim_pending_task(Some(&created.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(claimed.status, TaskStatus::Claimed);
        assert!(claimed.claimed_at.is_some());

        let waiter_bus = bus.clone();
        let task_id = created.task_id.clone();
        let seq = claimed.seq;
        let waiter = tokio::spawn(async move {
            waiter_bus
                .wait_for_change(&task_id, seq, Duration::from_secs(5))
                .await
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = tokio::time::Instant::now();
        bus.report_task_done(
            &created.task_id,
            ReportSubmission {
                status: ReportStatus::Completed,
                summary: "All done".into(),
                changed_files: vec!["src/lib.rs".into()],
                verification: Some("cargo check ok".into()),
                blockers: vec![],
                questions: vec![],
                risk_points: vec![],
                acceptance_passed: None,
                symbol_summary: None,
            },
        )
        .unwrap();

        let snap = waiter.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(snap.task.status, TaskStatus::Completed);
        assert_eq!(snap.task.report.unwrap().summary, "All done");
    }

    #[test]
    fn conflict_and_force_override_work() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let first = bus.submit_task(sample_req("First", false)).unwrap();
        let err = bus.submit_task(sample_req("Second", false)).unwrap_err();
        assert!(matches!(err, TaskBusError::Conflict(id) if id == first.task_id));

        let second = bus.submit_task(sample_req("Second", true)).unwrap();
        assert_ne!(second.task_id, first.task_id);
        let old = bus.get_task(&first.task_id).unwrap();
        assert_eq!(old.task.status, TaskStatus::Cancelled);
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(second.task_id.as_str())
        );
    }

    #[test]
    fn corrupt_tasks_json_fails_closed() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join(".mcp-trash")).unwrap();
        fs::write(temp.path().join(TASKS_PATH), "{not-valid-json").unwrap();
        assert!(TaskBus::load(temp.path()).is_err());
        assert_eq!(
            fs::read_to_string(temp.path().join(TASKS_PATH)).unwrap(),
            "{not-valid-json"
        );
    }

    #[test]
    fn heartbeat_tracks_inflight_and_promotes_claimed_to_running() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let task = bus.submit_task(sample_req("Analyze", false)).unwrap();
        bus.claim_pending_task(None).unwrap();
        bus.on_tool_start("code_search");
        assert_eq!(bus.in_flight_calls(), 1);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(snap.task.status, TaskStatus::Running);
        assert_eq!(snap.mcp_heartbeat.total_calls_for_task, 1);
        bus.on_tool_finish("code_search", true, 42);
        assert_eq!(bus.in_flight_calls(), 0);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(snap.mcp_heartbeat.recent_tools.len(), 1);
        assert_eq!(snap.mcp_heartbeat.recent_tools[0].tool, "code_search");
    }

    #[test]
    fn legacy_tasks_json_deserializes_with_serde_defaults() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join(".mcp-trash")).unwrap();
        let legacy = serde_json::json!({
            "tasks": [{
                "task_id": "task_legacy_1",
                "mode": "new",
                "status": "completed",
                "prompt": "Legacy prompt",
                "constraints": [],
                "acceptance_criteria": ["old note"],
                "context_files": [],
                "review_feedback": null,
                "base_head": null,
                "created_at": "2026-01-01T00:00:00Z",
                "claimed_at": null,
                "updated_at": "2026-01-01T00:00:00Z",
                "completed_at": "2026-01-01T00:01:00Z",
                "report": {
                    "status": "completed",
                    "summary": "Done",
                    "changed_files": [],
                    "verification": null,
                    "blockers": [],
                    "questions": [],
                    "reported_at": "2026-01-01T00:01:00Z"
                },
                "seq": 1
            }]
        });
        fs::write(
            temp.path().join(TASKS_PATH),
            serde_json::to_string_pretty(&legacy).unwrap(),
        )
        .unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let snap = bus.get_task("task_legacy_1").unwrap();
        assert_eq!(
            snap.task.acceptance_timeout_sec,
            DEFAULT_ACCEPTANCE_TIMEOUT_SEC
        );
        assert_eq!(
            snap.task.max_acceptance_retries,
            DEFAULT_MAX_ACCEPTANCE_RETRIES
        );
        assert!(snap.task.acceptance_commands.is_empty());
        assert!(snap.task.template.is_none());
        let rep = snap.task.report.unwrap();
        assert!(rep.risk_points.is_empty());
        assert!(rep.acceptance_passed.is_none());
    }

    #[test]
    fn acceptance_cwd_validation_enforces_sandbox_and_unrestricted_mode() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        let sub = root.join("sub");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let sandbox_bus = TaskBus::load(&root).unwrap();
        let mut bad_rel = sample_req("bad cwd", false);
        bad_rel.acceptance_cwd = Some("../outside".into());
        assert!(matches!(
            sandbox_bus.submit_task(bad_rel),
            Err(TaskBusError::InvalidInput(_))
        ));

        let mut missing = sample_req("missing cwd", false);
        missing.acceptance_cwd = Some("nope".into());
        assert!(matches!(
            sandbox_bus.submit_task(missing),
            Err(TaskBusError::InvalidInput(_))
        ));

        let mut good = sample_req("good cwd", true);
        good.acceptance_cwd = Some("sub".into());
        assert!(sandbox_bus.submit_task(good).is_ok());

        let unrestricted_bus = TaskBus::load(&root).unwrap().with_unrestricted(true);
        let mut abs = sample_req("abs cwd", true);
        abs.acceptance_cwd = Some(outside.display().to_string());
        assert!(unrestricted_bus.submit_task(abs).is_ok());
    }

    #[test]
    fn result_delimiters_avoid_html_angle_brackets() {
        let (open, close) = result_delimiters("9ca1047b3875d62e");
        assert_eq!(open, "[[[GL_RESULT_9ca1047b3875d62e]]]");
        assert_eq!(close, "[[[END_GL_RESULT_9ca1047b3875d62e]]]");
        assert!(!open.contains('<') && !open.contains('>'));
        assert!(!close.contains('<') && !close.contains('>'));
    }

    #[test]
    fn parse_stale_task_sec_handles_default_zero_and_override() {
        assert_eq!(parse_stale_task_sec(None), DEFAULT_STALE_TASK_SEC);
        assert_eq!(parse_stale_task_sec(Some("0")), 0);
        assert_eq!(parse_stale_task_sec(Some("300")), 300);
        assert_eq!(parse_stale_task_sec(Some("bad")), DEFAULT_STALE_TASK_SEC);
    }

    #[test]
    fn reap_stale_zombie_task_releases_bus_and_respects_in_flight_calls() {
        let dir = tempfile::tempdir().unwrap();
        let bus = TaskBus::load(dir.path()).unwrap();

        let first = bus.submit_task(sample_req("stale recon", false)).unwrap();
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(first.task_id.as_str())
        );

        // Backdate updated_at by 10 minutes and verify in_flight_calls protects it.
        let ten_min_ago = (Utc::now() - chrono::Duration::minutes(10))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        {
            let mut guard = bus.state.lock().unwrap();
            guard.data.tasks.last_mut().unwrap().updated_at = ten_min_ago;
            guard.heartbeat.in_flight_calls = 1;
            assert!(bus.reap_stale_locked(&mut guard, 180).is_none());
            guard.heartbeat.in_flight_calls = 0;
        }

        // Now idle with in_flight_calls == 0: active_task_id should auto-reap it.
        assert!(bus.active_task_id().is_none());
        let snap = bus.get_task(&first.task_id).unwrap();
        assert_eq!(snap.task.status, TaskStatus::TimedOut);

        // Next submission must succeed without 409 Conflict.
        let second = bus.submit_task(sample_req("fresh recon", false)).unwrap();
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(second.task_id.as_str())
        );
    }
}
