use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::guard::truncate_utf8;
use crate::metrics::TaskMetrics;
use crate::redact::TextKind;
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{AcceptanceAttempt, TaskRecord, TaskStatus, TaskTemplate};

use super::review::CrossReviewSummary;
use super::session::{TaskEnvelope, WebSessionMeta};
use super::{OutputFormat, exit_code_for_status, exit_reason_for_code};

const MAX_WEB_EXCERPT_BYTES: usize = 400;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FullDelegateReport {
    pub task_id: String,
    pub status: TaskStatus,
    pub exit_code: i32,
    pub exit_reason: String,
    pub duration_ms: u64,
    pub mcp_tool_calls: u64,
    pub chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_passed: Option<bool>,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default)]
    pub acceptance_summary: Vec<String>,
    #[serde(default)]
    pub acceptance_history: Vec<AcceptanceAttempt>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_summary: Option<String>,
    pub git_diff_stat: String,
    pub ledger_summary: String,
    #[serde(default)]
    pub risk_points: Vec<String>,
    pub questions: Vec<String>,
    pub blockers: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial_output: bool,
    pub web_reply_excerpt: Option<String>,
    pub action_required: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<CrossReviewSummary>,
    #[serde(default, flatten)]
    pub isolation: Option<crate::runtime_state::IsolationResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_copy_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_copy_pending_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_source: Option<String>,
    #[serde(default)]
    pub prompt_truncated_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_phase: Option<String>,
    #[serde(default)]
    pub metrics: TaskMetrics,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalated_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns_used: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct DelegateReport {
    pub task_id: String,
    pub status: TaskStatus,
    pub exit_code: i32,
    pub exit_reason: String,
    pub duration_ms: u64,
    pub mcp_tool_calls: u64,
    pub chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_passed: Option<bool>,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance_summary: Vec<String>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub git_diff_stat: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risk_points: Vec<String>,
    pub questions: Vec<String>,
    pub blockers: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial_output: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_reply_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_required: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<CrossReviewSummary>,
    #[serde(default, flatten)]
    pub isolation: Option<crate::runtime_state::IsolationResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_copy_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_copy_pending_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_source: Option<String>,
    #[serde(default)]
    pub prompt_truncated_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_phase: Option<String>,
    #[serde(default)]
    pub metrics: TaskMetrics,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalated_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns_used: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
}

impl DelegateReport {
    pub fn from_task(task: &TaskRecord) -> Self {
        let mut report = Self {
            task_id: task.task_id.clone(),
            status: task.status,
            ..Default::default()
        };
        report.reconcile_task(task);
        report
    }

    pub fn reconcile_task(&mut self, task: &TaskRecord) {
        let changed = self.status != task.status;
        if changed {
            if !self.summary.is_empty() {
                self.worker_error = Some(format!(
                    "worker reported {:?}: {}",
                    self.status, self.summary
                ));
            }
            self.summary = format!("Task ended with status {:?}.", task.status);
            self.action_required = None;
            self.retry_after_sec = None;
        }
        self.status = task.status;
        let review_rejected = task.status == TaskStatus::Completed
            && self.review.is_some()
            && matches!(
                self.exit_code,
                super::EXIT_REVIEW_REJECTED | super::EXIT_NEEDS_HUMAN
            );
        let worker_failed =
            task.status == TaskStatus::Failed && matches!(self.exit_code, 1 | 10..=13);
        if !review_rejected && !worker_failed {
            self.exit_code = exit_code_for_status(task.status);
        }
        self.exit_reason = exit_reason_for_code(self.exit_code).into();
        self.partial_output |= has_partial_output(task.status);
        self.prompt_truncated_bytes = task.prompt_truncated_bytes;
        self.acceptance_attempts = task.acceptance_attempts;
        self.metrics.mcp_tool_calls = self.mcp_tool_calls;
        self.metrics.acceptance_ms = task.acceptance_history.iter().fold(0u64, |sum, attempt| {
            sum.saturating_add(attempt.total_duration_ms)
        });
        self.acceptance_summary = format_acceptance_summary(&task.acceptance_history);
        if let Some(saved) = &task.report {
            if changed || self.summary.is_empty() {
                self.summary.clone_from(&saved.summary);
            }
            if changed || self.changed_files.is_empty() {
                self.changed_files.clone_from(&saved.changed_files);
            }
            for (dest, source) in [
                (&mut self.risk_points, &saved.risk_points),
                (&mut self.blockers, &saved.blockers),
                (&mut self.questions, &saved.questions),
            ] {
                if changed || dest.is_empty() {
                    dest.clone_from(source);
                }
            }
            self.acceptance_passed = saved.acceptance_passed.or(self.acceptance_passed);
        }
        self.acceptance_passed = self
            .acceptance_passed
            .or_else(|| task.acceptance_history.last().map(|a| a.passed));
    }

    pub(crate) fn bounded_for_storage(mut self) -> io::Result<Self> {
        const LIMIT: usize = crate::budgets::COMPACT_REPORT_BYTES;
        if crate::budgets::encode_json(&self, LIMIT).is_ok() {
            return Ok(self);
        }
        self.partial_output = true;
        self.git_diff_stat = truncate_utf8(&self.git_diff_stat, 32 * 1024, "...[see full report]");
        if let Some(isolation) = &mut self.isolation {
            isolation.diff_stat =
                truncate_utf8(&isolation.diff_stat, 32 * 1024, "...[see full report]");
        }
        if crate::budgets::encode_json(&self, LIMIT).is_ok() {
            return Ok(self);
        }
        self.summary = truncate_utf8(&self.summary, 8192, "...[see full report]");
        for field in [
            &mut self.worker_error,
            &mut self.report_copy_error,
            &mut self.web_reply_excerpt,
            &mut self.action_required,
            &mut self.chat_url,
            &mut self.ui_mode,
            &mut self.web_model,
            &mut self.model_source,
            &mut self.target_id,
            &mut self.send_phase,
        ]
        .into_iter()
        .flatten()
        {
            *field = truncate_utf8(field, 2048, "...");
        }
        for values in [
            &mut self.changed_files,
            &mut self.questions,
            &mut self.risk_points,
            &mut self.blockers,
            &mut self.acceptance_summary,
            &mut self.requested_models,
        ] {
            values.truncate(16);
            for value in values {
                *value = truncate_utf8(value, 512, "...");
            }
        }
        if crate::budgets::encode_json(&self, LIMIT).is_err() {
            self.review = None;
        }
        crate::budgets::encode_json(&self, LIMIT)?;
        Ok(self)
    }
}

pub(super) struct ReportContext<'a> {
    pub(super) task_id: &'a str,
    pub(super) started: Instant,
    pub(super) chat_url: Option<String>,
    pub(super) web_meta: &'a WebSessionMeta,
    pub(super) requested_models: &'a [String],
    pub(super) envelope: Option<&'a TaskEnvelope>,
    pub(super) workspace_root: Option<&'a Path>,
    pub(super) report_path_override: Option<&'a Path>,
    pub(super) redactor: &'a crate::redact::Redactor,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct ReportAssemblyInput {
    pub(super) summary: String,
    pub(super) changed_files: Vec<String>,
    pub(super) verification: Option<String>,
    pub(super) git_stat: String,
    pub(super) risk_points: Vec<String>,
    pub(super) questions: Vec<String>,
    pub(super) blockers: Vec<String>,
    pub(super) web_reply_excerpt: Option<String>,
    pub(super) action_required: Option<String>,
    pub(super) allow_compact_excerpt: bool,
}

pub(super) struct ReportPersistence {
    pub(super) report: DelegateReport,
    pub(super) saved_to_requested_path: bool,
}

pub(super) async fn build_final_report(
    ctx: &ReportContext<'_>,
    status: TaskStatus,
    web_reply_excerpt: Option<String>,
    action_required: Option<String>,
) -> DelegateReport {
    let git_stat = ctx.git_stat().await;
    let rep = ctx.envelope.and_then(|e| e.task.report.as_ref());
    let raw_summary_empty = rep.is_none_or(|r| r.summary.trim().is_empty());
    let summary = rep.map(|r| r.summary.clone()).unwrap_or_else(|| match status {
        TaskStatus::CompletedUnreported => "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat.".into(),
        TaskStatus::NeedsInput => "Gemini Web asked a clarifying question; see web_reply_excerpt.".into(),
        TaskStatus::TimedOut => "Delegated task timed out.".into(),
        TaskStatus::Cancelled => "Delegated task was cancelled.".into(),
        _ => format!("Task ended with status {status:?}."),
    });
    assemble_and_persist_reports(
        ctx,
        status,
        ReportAssemblyInput {
            summary,
            changed_files: rep.map(|r| r.changed_files.clone()).unwrap_or_default(),
            verification: rep.and_then(|r| r.verification.clone()),
            git_stat,
            risk_points: rep.map(|r| r.risk_points.clone()).unwrap_or_default(),
            questions: rep.map(|r| r.questions.clone()).unwrap_or_default(),
            blockers: rep.map(|r| r.blockers.clone()).unwrap_or_default(),
            web_reply_excerpt,
            action_required,
            allow_compact_excerpt: raw_summary_empty,
        },
    )
    .report
}

pub(super) async fn build_human_report(
    ctx: &ReportContext<'_>,
    reason: &str,
    reply: String,
) -> DelegateReport {
    let git_stat = ctx.git_stat().await;
    assemble_and_persist_reports(
        ctx,
        TaskStatus::NeedsHuman,
        ReportAssemblyInput {
            summary: reason.to_owned(),
            git_stat,
            blockers: vec![reason.to_owned()],
            web_reply_excerpt: Some(reply),
            action_required: Some(reason.to_owned()),
            ..Default::default()
        },
    )
    .report
}

pub(super) fn has_partial_output(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::NeedsHuman | TaskStatus::TimedOut | TaskStatus::CompletedUnreported
    )
}

pub(super) fn assemble_and_persist_reports(
    ctx: &ReportContext<'_>,
    status: TaskStatus,
    input: ReportAssemblyInput,
) -> ReportPersistence {
    let mut payload = serde_json::to_value(input).expect("report fields are serializable");
    ctx.redactor.redact_value(&mut payload);
    let input: ReportAssemblyInput =
        serde_json::from_value(payload).expect("report fields preserve their types");
    let exit_code = exit_code_for_status(status);
    let exit_reason = exit_reason_for_code(exit_code).to_owned();
    let partial_output = has_partial_output(status);
    let duration_ms = ctx.started.elapsed().as_millis() as u64;
    let mcp_tool_calls = ctx
        .envelope
        .map_or(0, |e| e.mcp_heartbeat.total_calls_for_task);
    let mcp_tool_time_ms = ctx
        .envelope
        .map_or(0, |e| e.mcp_heartbeat.total_tool_duration_ms);
    let ledger_summary = ctx
        .envelope
        .and_then(|e| e.ledger_summary.as_deref())
        .unwrap_or("")
        .to_owned();
    let acceptance_attempts = ctx.envelope.map_or(0, |e| e.task.acceptance_attempts);
    let mut acceptance_history = ctx
        .envelope
        .map(|e| e.task.acceptance_history.clone())
        .unwrap_or_default();
    for attempt in &mut acceptance_history {
        for result in &mut attempt.results {
            let kind = crate::redact::text_kind_for_command(&result.command);
            result.command = ctx.redactor.redact(kind, &result.command);
            result.output_tail = ctx.redactor.redact(kind, &result.output_tail);
        }
    }
    let acceptance_passed = if status == TaskStatus::CompletedUnreported
        && ctx.envelope.is_some_and(|e| {
            !e.task.acceptance_commands.is_empty()
                && !e.task.template.is_some_and(TaskTemplate::is_read_only)
        }) {
        Some(false)
    } else {
        ctx.envelope
            .and_then(|e| e.task.report.as_ref().and_then(|r| r.acceptance_passed))
            .or_else(|| acceptance_history.last().map(|a| a.passed))
    };
    let acceptance_summary = format_acceptance_summary(&acceptance_history);
    let acceptance_ms = acceptance_history.iter().fold(0u64, |sum, attempt| {
        sum.saturating_add(attempt.total_duration_ms)
    });
    let metrics = TaskMetrics {
        mcp_tool_calls,
        mcp_tool_time_ms,
        acceptance_ms,
        total_ms: duration_ms,
        ..Default::default()
    };
    let safe = |text: &str| ctx.redactor.redact(TextKind::Source, text);
    let chat_url = ctx.chat_url.as_deref().map(safe);
    let ui_mode = ctx.web_meta.ui_mode.as_deref().map(safe);
    let web_model = ctx.web_meta.web_model.as_deref().map(safe);
    let target_id = ctx.web_meta.target_id.as_deref().map(safe);
    let send_phase = ctx.web_meta.send_phase.as_deref().map(safe);
    let requested_models = ctx
        .requested_models
        .iter()
        .map(|model| safe(model))
        .collect::<Vec<_>>();

    let mut full_report = FullDelegateReport {
        task_id: ctx.task_id.to_owned(),
        status,
        exit_code,
        exit_reason: exit_reason.clone(),
        duration_ms,
        mcp_tool_calls,
        chat_url: chat_url.clone(),
        ui_mode: ui_mode.clone(),
        web_model: web_model.clone(),
        requested_models: requested_models.clone(),
        report_path: None,
        acceptance_passed,
        acceptance_attempts,
        acceptance_summary: acceptance_summary.clone(),
        acceptance_history,
        summary: input.summary.clone(),
        changed_files: input.changed_files.clone(),
        verification: input.verification,
        symbol_summary: ctx
            .envelope
            .and_then(|env| env.task.report.as_ref())
            .and_then(|report| report.symbol_summary.clone()),
        git_diff_stat: input.git_stat.clone(),
        ledger_summary,
        risk_points: input.risk_points.clone(),
        questions: input.questions.clone(),
        blockers: input.blockers.clone(),
        partial_output,
        web_reply_excerpt: input.web_reply_excerpt.clone(),
        action_required: input.action_required.clone(),
        review: None,
        isolation: None,
        retry_after_sec: None,
        model_source: ctx.web_meta.model_source.clone(),
        prompt_truncated_bytes: ctx.web_meta.prompt_truncated_bytes,
        target_id: target_id.clone(),
        send_phase: send_phase.clone(),
        metrics: metrics.clone(),
        ..Default::default()
    };
    let saved_to_requested_path = persist_with_recovery(
        &mut full_report,
        ctx.workspace_root,
        ctx.report_path_override,
    );

    let compact_excerpt = if (input.allow_compact_excerpt
        && matches!(
            status,
            TaskStatus::CompletedUnreported | TaskStatus::NeedsInput | TaskStatus::NeedsHuman
        ))
        || (partial_output && full_report.report_path.is_none())
    {
        input
            .web_reply_excerpt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| truncate_utf8(s, MAX_WEB_EXCERPT_BYTES, "…"))
    } else {
        None
    };
    let compact_requested_models = if ctx.requested_models.len() > 1 {
        requested_models
    } else {
        Vec::new()
    };

    let report = DelegateReport {
        task_id: ctx.task_id.to_owned(),
        status,
        exit_code,
        exit_reason,
        duration_ms,
        mcp_tool_calls,
        chat_url,
        ui_mode,
        web_model,
        requested_models: compact_requested_models,
        report_path: full_report.report_path,
        acceptance_passed,
        acceptance_attempts,
        acceptance_summary,
        summary: input.summary,
        changed_files: input.changed_files,
        git_diff_stat: input.git_stat,
        risk_points: input.risk_points,
        questions: input.questions,
        blockers: full_report.blockers,
        partial_output,
        web_reply_excerpt: compact_excerpt,
        action_required: input.action_required,
        review: None,
        isolation: None,
        retry_after_sec: None,
        model_source: ctx.web_meta.model_source.clone(),
        prompt_truncated_bytes: ctx.web_meta.prompt_truncated_bytes,
        target_id,
        send_phase,
        metrics,
        ..Default::default()
    };
    ReportPersistence {
        report,
        saved_to_requested_path,
    }
}

pub(super) fn update_persisted_full_report(compact: &mut DelegateReport) {
    let Some(path) = compact.report_path.as_deref().map(Path::new) else {
        return;
    };
    if let Err(err) = update_managed_full_report(path, compact) {
        let blocker = format!("Could not update report at {}: {err}", path.display());
        eprintln!("gemlatch delegate: {blocker}");
        compact.blockers.insert(0, blocker);
    }
}

pub fn update_managed_full_report(path: &Path, compact: &DelegateReport) -> io::Result<()> {
    let mut full: FullDelegateReport =
        match crate::budgets::read_file(path, crate::budgets::REPORT_BYTES) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => FullDelegateReport {
                task_id: compact.task_id.clone(),
                duration_ms: compact.duration_ms,
                mcp_tool_calls: compact.mcp_tool_calls,
                chat_url: compact.chat_url.clone(),
                ui_mode: compact.ui_mode.clone(),
                web_model: compact.web_model.clone(),
                requested_models: compact.requested_models.clone(),
                acceptance_passed: compact.acceptance_passed,
                acceptance_attempts: compact.acceptance_attempts,
                acceptance_summary: compact.acceptance_summary.clone(),
                summary: compact.summary.clone(),
                changed_files: compact.changed_files.clone(),
                git_diff_stat: compact.git_diff_stat.clone(),
                risk_points: compact.risk_points.clone(),
                questions: compact.questions.clone(),
                blockers: compact.blockers.clone(),
                partial_output: compact.partial_output,
                web_reply_excerpt: compact.web_reply_excerpt.clone(),
                target_id: compact.target_id.clone(),
                send_phase: compact.send_phase.clone(),
                ..Default::default()
            },
            Err(error) => return Err(error),
        };
    full.partial_output = compact.partial_output;
    full.worker_error.clone_from(&compact.worker_error);
    full.report_copy_error
        .clone_from(&compact.report_copy_error);
    full.report_copy_pending_since = compact.report_copy_pending_since;
    full.metrics = compact.metrics.clone();
    full.model_source.clone_from(&compact.model_source);
    full.prompt_truncated_bytes = compact.prompt_truncated_bytes;
    if compact.target_id.is_some() {
        full.target_id.clone_from(&compact.target_id);
    }
    if compact.send_phase.is_some() {
        full.send_phase.clone_from(&compact.send_phase);
    }
    if full.status != compact.status || full.summary.is_empty() {
        full.summary.clone_from(&compact.summary);
        full.changed_files.clone_from(&compact.changed_files);
        full.questions.clone_from(&compact.questions);
        full.risk_points.clone_from(&compact.risk_points);
        full.blockers.clone_from(&compact.blockers);
    }
    full.acceptance_passed = compact.acceptance_passed;
    full.acceptance_attempts = compact.acceptance_attempts;
    full.exit_code = compact.exit_code;
    full.exit_reason = compact.exit_reason.clone();
    full.status = compact.status;
    full.action_required = compact.action_required.clone();
    full.review = compact.review.clone();
    full.isolation = compact.isolation.clone();
    full.retry_after_sec = compact.retry_after_sec;
    write_full_report(&mut full, path)
}

/// A compact receipt may omit fields or truncate the diff. Only copy the delivery
/// outcome back into an already finalized full report.
pub fn save_report_copy_result(
    source: &Path,
    target: &Path,
    error: Option<String>,
) -> io::Result<()> {
    let bytes = crate::budgets::read_file(source, crate::budgets::REPORT_BYTES)?;
    let mut full: FullDelegateReport = serde_json::from_slice(&bytes)?;
    full.report_copy_pending_since = None;
    full.report_copy_error = error;
    write_full_report(&mut full, target)
}

fn format_acceptance_summary(history: &[AcceptanceAttempt]) -> Vec<String> {
    let Some(last) = history.last() else {
        return Vec::new();
    };
    last.results
        .iter()
        .map(|r| {
            let verdict = if r.passed { "PASS" } else { "FAIL" };
            let detail = if r.timed_out {
                "timeout".to_owned()
            } else if let Some(code) = r.exit_code {
                format!("exit={code}")
            } else {
                "exit=none".to_owned()
            };
            format!("{} => {verdict} ({detail}, {}ms)", r.command, r.duration_ms)
        })
        .collect()
}

fn default_report_path(workspace_root: &Path, task_id: &str) -> PathBuf {
    workspace_root
        .join(".mcp-trash")
        .join("reports")
        .join(format!("{task_id}.json"))
}

fn persist_with_recovery(
    report: &mut FullDelegateReport,
    workspace_root: Option<&Path>,
    override_path: Option<&Path>,
) -> bool {
    let root = workspace_root.unwrap_or(Path::new("."));
    let default = default_report_path(root, &report.task_id);
    let requested = override_path.map_or_else(|| default.clone(), |path| root.join(path));
    let err = match write_full_report(report, &requested) {
        Ok(()) => return true,
        Err(err) => err,
    };
    let blocker = format!("Could not save report to {}: {err}", requested.display());
    eprintln!("gemlatch delegate: {blocker}");
    report.blockers.insert(0, blocker);
    if !report.partial_output {
        return false;
    }
    if requested != default {
        match write_full_report(report, &default) {
            Ok(()) => return false,
            Err(err) => report.blockers.push(format!(
                "Could not save recovery report to {}: {err}",
                default.display()
            )),
        }
    }

    let mut recover_in_temp = || {
        let dir = tempfile::Builder::new()
            .prefix("gemlatch-recovery-")
            .tempdir()?;
        write_full_report(report, &dir.path().join("report.json"))?;
        let _ = dir.keep();
        Ok::<(), io::Error>(())
    };
    if let Err(err) = recover_in_temp() {
        let blocker = format!("Could not save a temporary recovery report: {err}");
        eprintln!("gemlatch delegate: {blocker}");
        report.blockers.push(blocker);
    }
    false
}

fn write_full_report(report: &mut FullDelegateReport, target: &Path) -> io::Result<()> {
    report.report_path = None;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = target.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "report path has no filename")
    })?;
    fs::create_dir_all(parent)?;
    let abs_target = fs::canonicalize(parent)?.join(name);
    report.report_path = Some(strip_verbatim_prefix(&abs_target).display().to_string());
    let save = || {
        let bytes = crate::budgets::encode_json(&report, crate::budgets::REPORT_BYTES)?;
        let mut temp = NamedTempFile::new_in(parent)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(&abs_target).map_err(|error| error.error)?;
        Ok(())
    };
    let result = save();
    if result.is_err() {
        report.report_path = None;
    }
    result
}
pub fn serialize_bounded_json(report: &DelegateReport, max_bytes: usize) -> String {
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
    if let Some(ref mut excerpt) = trimmed.web_reply_excerpt {
        *excerpt = truncate_utf8(excerpt, MAX_WEB_EXCERPT_BYTES, "…");
    }
    for cap in [1024usize, 512, 256, 128, 64, 0] {
        if cap == 0 {
            trimmed.web_reply_excerpt = None;
            if let Some(ref mut rev) = trimmed.review {
                rev.summary = None;
            }
        } else {
            if let Some(ref mut excerpt) = trimmed.web_reply_excerpt {
                *excerpt = truncate_utf8(excerpt, cap.min(MAX_WEB_EXCERPT_BYTES), "…");
            }
            if let Some(ref mut rev) = trimmed.review
                && let Some(ref mut rev_sum) = rev.summary
            {
                *rev_sum = truncate_utf8(rev_sum, cap.min(256), "…");
            }
        }
        trimmed.git_diff_stat = truncate_utf8(&trimmed.git_diff_stat, cap, "…");
        if let Some(isolation) = &mut trimmed.isolation {
            isolation.diff_stat = truncate_utf8(&isolation.diff_stat, cap, "…");
            if let Some(reason) = &mut isolation.preservation_error {
                *reason = truncate_utf8(reason, cap.max(128), "…");
            }
        }
        trimmed.summary = truncate_utf8(&trimmed.summary, cap.max(128), "…");
        if let Some(ref mut action) = trimmed.action_required {
            *action = truncate_utf8(action, cap.max(64), "…");
        }
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    trimmed.web_reply_excerpt = None;
    trimmed.git_diff_stat.clear();
    trimmed.changed_files.truncate(8);
    trimmed.acceptance_summary.truncate(4);
    trimmed.risk_points.truncate(4);
    trimmed.questions.truncate(4);
    trimmed.blockers.truncate(4);
    trimmed.requested_models.clear();
    if let Some(ref mut rev) = trimmed.review {
        rev.summary = None;
        rev.review_chat_url = None;
        rev.review_report_path = None;
    }
    trimmed.summary = truncate_utf8(&trimmed.summary, 128, "…");
    if let Ok(compact) = serde_json::to_string(&trimmed)
        && compact.len() <= max_bytes
    {
        return compact;
    }
    trimmed.changed_files.clear();
    trimmed.acceptance_summary.clear();
    trimmed.risk_points.clear();
    trimmed.questions.clear();
    trimmed.blockers.clear();
    trimmed.action_required = None;
    trimmed.chat_url = None;
    trimmed.ui_mode = None;
    trimmed.web_model = None;
    for sum_cap in [128usize, 64, 32, 0] {
        trimmed.summary = if sum_cap == 0 {
            String::new()
        } else {
            truncate_utf8(&trimmed.summary, sum_cap, "…")
        };
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    trimmed.review = None;
    // Paths are actionable recovery coordinates. Never truncate a path into a
    // plausible but unusable value, or discard isolation state for ordinary prose.
    if let Some(text) = recovery_fallback(report, max_bytes) {
        return text;
    }
    let minimal = serde_json::json!({
        "task_id": report.task_id, "status": report.status, "exit_code": report.exit_code, "exit_reason": report.exit_reason
    }).to_string();
    if minimal.len() <= max_bytes {
        minimal
    } else if max_bytes >= 39 {
        format!("{{\"exit_code\":{},\"truncated\":true}}", report.exit_code)
    } else {
        "{}".into()
    }
}

fn recovery_fallback(report: &DelegateReport, max_bytes: usize) -> Option<String> {
    let isolation = report.isolation.as_ref()?;
    let mut receipt = serde_json::json!({
        "task_id": report.task_id, "status": report.status,
        "exit_code": report.exit_code, "exit_reason": report.exit_reason,
        "report_path": report.report_path,
        "isolation": {
            "artifact_status": isolation.artifact_status,
            "retained_worktree": isolation.retained_worktree,
            "recovery_path": isolation.recovery_path,
            "delivery_patch_path": isolation.delivery_patch_path,
            "recovery_sha256": isolation.recovery_sha256,
            "delivery_tree": isolation.delivery_tree,
            "merge_command": isolation.merge_command,
            "patch_applicable": isolation.patch_applicable,
            "preservation_error": isolation.preservation_error.as_ref().map(|reason| truncate_utf8(reason, 256, "…")),
        }
    });
    let fields = [
        "preservation_error",
        "delivery_tree",
        "recovery_sha256",
        "merge_command",
        "delivery_patch_path",
    ];
    for field in fields {
        let text = receipt.to_string();
        if text.len() <= max_bytes {
            return Some(text);
        }
        receipt["isolation"].as_object_mut()?.remove(field);
    }
    receipt.as_object_mut()?.remove("exit_reason");
    let text = receipt.to_string();
    if text.len() <= max_bytes {
        return Some(text);
    }
    receipt.as_object_mut()?.remove("report_path");
    let text = receipt.to_string();
    if text.len() <= max_bytes {
        return Some(text);
    }
    // Prefer the retained workspace for blocked recovery; otherwise prefer the
    // verified raw artifact. The full report retains all omitted coordinates.
    if isolation.retained_worktree.is_some() {
        receipt["isolation"]
            .as_object_mut()?
            .remove("recovery_path");
    } else {
        receipt["isolation"]
            .as_object_mut()?
            .remove("retained_worktree");
    }
    let text = receipt.to_string();
    if text.len() <= max_bytes {
        return Some(text);
    }
    receipt["isolation"]
        .as_object_mut()?
        .remove("recovery_path");
    receipt["isolation"]
        .as_object_mut()?
        .remove("retained_worktree");
    receipt["isolation"]["recovery_details_omitted"] = serde_json::json!(true);
    let text = receipt.to_string();
    (text.len() <= max_bytes).then_some(text)
}

fn append_isolation_markdown(out: &mut String, isolation: &crate::runtime_state::IsolationResult) {
    if let Some(status) = &isolation.artifact_status {
        out.push_str(&format!("- **Artifact status**: `{status}`\n"));
    }
    if let Some(path) = &isolation.retained_worktree {
        out.push_str(&format!(
            "- **Retained worktree**: `{}` (do not remove before verified recovery)\n",
            strip_verbatim_prefix(path).display()
        ));
    }
    if let Some(path) = &isolation.recovery_path {
        out.push_str(&format!(
            "- **Private recovery artifact**: `{}`\n",
            strip_verbatim_prefix(path).display()
        ));
    }
    if let Some(reason) = &isolation.preservation_error {
        out.push_str(&format!(
            "- **Preservation error**: {}\n",
            truncate_utf8(reason, 256, "…")
        ));
    }
    if let Some(path) = &isolation.delivery_patch_path {
        out.push_str(&format!(
            "- **Private delivery patch**: `{}`\n",
            strip_verbatim_prefix(path).display()
        ));
    }
    if let Some(hash) = &isolation.recovery_sha256 {
        out.push_str(&format!("- **Recovery SHA256**: `{hash}`\n"));
    }
    if let Some(tree) = &isolation.delivery_tree {
        out.push_str(&format!("- **Delivery tree**: `{tree}`\n"));
    }
    out.push_str(&format!(
        "- **Isolation branch**: `{}`\n",
        isolation.isolation_branch
    ));
    if let Some(command) = &isolation.merge_command {
        out.push_str(&format!("- **Merge command**: `{command}`\n"));
    }
    if let Some(path) = &isolation.patch_path {
        out.push_str(&format!(
            "- **Inspection patch**: `{}` ({})\n",
            strip_verbatim_prefix(path).display(),
            if isolation.patch_applicable {
                "applicable text patch"
            } else {
                "inspection only; do not apply"
            }
        ));
    }
}

pub(super) fn emit_report(report: &DelegateReport, format: OutputFormat, max_stdout_bytes: usize) {
    match format {
        OutputFormat::Json => {
            println!("{}", serialize_bounded_json(report, max_stdout_bytes));
        }
        OutputFormat::Markdown => {
            let mut out = format!(
                "## GemLatch Delegate Report (`{}`)\n- **Status**: `{:?}` (exit={})\n- **Duration**: {} ms\n- **MCP calls**: {}\n",
                report.task_id,
                report.status,
                report.exit_code,
                report.duration_ms,
                report.mcp_tool_calls
            );
            if let Some(path) = &report.report_path {
                out.push_str(&format!("- **Full Report**: `{path}`\n"));
            }
            if let Some(isolation) = &report.isolation {
                append_isolation_markdown(&mut out, isolation);
            }
            if let Some(retry) = report.retry_after_sec {
                out.push_str(&format!("- **Retry after** {retry}s\n"));
            }
            if let Some(passed) = report.acceptance_passed {
                out.push_str(&format!(
                    "- **Acceptance**: {} (attempts: {})\n",
                    if passed { "PASS" } else { "FAIL" },
                    report.acceptance_attempts
                ));
            }
            if let Some(url) = &report.chat_url {
                out.push_str(&format!("- **Chat**: {url}\n"));
            }
            if let Some(mode) = &report.ui_mode {
                out.push_str(&format!("- **UI Mode**: `{mode}`\n"));
            }
            if let Some(model) = &report.web_model {
                out.push_str(&format!("- **Web Model**: `{model}`\n"));
            }
            if !report.acceptance_summary.is_empty() {
                out.push_str("\n### Acceptance Summary\n");
                for item in &report.acceptance_summary {
                    out.push_str(&format!("- {item}\n"));
                }
            }
            out.push_str(&format!("\n### Summary\n{}\n", report.summary));
            if let Some(error) = &report.report_copy_error {
                out.push_str(&format!("\nReport copy failed: {error}\n"));
            }
            if let Some(error) = &report.worker_error {
                out.push_str(&format!("\nWorker: {error}\n"));
            }
            if !report.questions.is_empty() {
                out.push_str("\n### Questions\n");
                for question in &report.questions {
                    out.push_str(&format!("- {question}\n"));
                }
            }
            if !report.blockers.is_empty() {
                out.push_str("\n### Blockers\n");
                for blocker in &report.blockers {
                    out.push_str(&format!("- {blocker}\n"));
                }
            }
            if report.report_path.is_none()
                && let Some(reply) = &report.web_reply_excerpt
            {
                out.push_str(&format!("\n### Reply Excerpt\n{reply}\n"));
            }
            if !report.risk_points.is_empty() {
                out.push_str("\n### Risk Points\n");
                for r in &report.risk_points {
                    out.push_str(&format!("- {r}\n"));
                }
            }
            if !report.git_diff_stat.trim().is_empty() {
                out.push_str(&format!(
                    "\n### Git Diff Stat\n```text\n{}\n```\n",
                    report.git_diff_stat.trim()
                ));
            }
            if let Some(action) = &report.action_required {
                out.push_str(&format!("\n### Action Required\n{action}\n"));
            }
            println!("{}", truncate_utf8(&out, max_stdout_bytes, "\n[truncated]"));
        }
    }
}

impl ReportContext<'_> {
    pub(super) async fn git_stat(&self) -> String {
        let Some(root) = self.workspace_root else {
            return "[Git status unavailable: workspace unknown]".into();
        };
        let base = self
            .envelope
            .and_then(|env| env.task.base_head.as_deref())
            .or(self.web_meta.base_head.as_deref());
        match Box::pin(workspace_changes(root, base)).await {
            Ok(stat) => stat,
            Err(e) => format!("[Git status unavailable: {e}]"),
        }
    }
}

async fn workspace_changes(root: &Path, base: Option<&str>) -> io::Result<String> {
    use crate::process::{CaptureMode, run_with_capture};
    let token = tokio_util::sync::CancellationToken::new();
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    let mut summary = String::new();
    let mut diff = vec!["diff", "--no-ext-diff", "--no-textconv", "--stat"];
    if let Some(base) = base {
        if !(7..=64).contains(&base.len()) || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other("invalid base commit"));
        }
        diff.push(base);
    }
    for args in [
        diff,
        vec!["status", "--porcelain=v1", "--untracked-files=normal"],
    ] {
        let mut command = crate::git_diff::git(root);
        command.args(&args).args(super::worktree::FULL_SCOPE);
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        if remaining == 0 {
            return Err(io::Error::other("timeout"));
        }
        let result = run_with_capture(
            command,
            remaining,
            65536,
            CaptureMode::Prefix,
            token.clone(),
        )
        .await?;
        if result.timed_out || result.cancelled {
            return Err(io::Error::other("timeout or cancellation"));
        }
        if result.exit_code != Some(0) {
            return Err(io::Error::other(format!(
                "git {} failed ({:?})",
                args[0], result.exit_code
            )));
        }
        if args[0] == "status" && !summary.is_empty() {
            for line in result.stdout.lines().filter(|line| line.starts_with("?? ")) {
                summary.push_str(line);
                summary.push('\n');
            }
        } else {
            summary.push_str(&result.stdout);
        }
        if result.stdout_truncated {
            summary.push_str("\n[Git output truncated]\n");
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod artifact_receipt_tests {
    use super::*;
    use crate::runtime_state::IsolationResult;

    #[tokio::test]
    async fn review_detects_untracked_staged_and_already_committed_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(root)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.test",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        assert!(workspace_changes(root, None).await.is_err());
        git(&["init"]);
        git(&["commit", "--allow-empty", "-m", "base"]);
        let base = git(&["rev-parse", "--short", "HEAD"]);
        for internal in [".mcp-trash", ".runtime"] {
            fs::create_dir(root.join(internal)).unwrap();
            fs::write(root.join(internal).join("state.json"), "{}").unwrap();
        }
        assert!(
            workspace_changes(root, Some(&base))
                .await
                .unwrap()
                .is_empty()
        );
        fs::write(root.join("added.txt"), "new\n").unwrap();
        for args in [&["add", "added.txt"][..], &["commit", "-m", "task"], &[]] {
            let changes = workspace_changes(root, Some(&base)).await.unwrap();
            assert!(changes.contains("added.txt"), "{changes}");
            if !args.is_empty() {
                git(args);
            }
        }
    }

    fn retained_report() -> DelegateReport {
        DelegateReport {
            task_id: "t_recovery".into(),
            summary: "large summary".repeat(1000),
            changed_files: vec!["large path".repeat(1000)],
            report_path: Some("/private/reports/full.json".into()),
            isolation: Some(IsolationResult {
                isolation_branch: "branch".repeat(1000),
                artifact_status: Some("worktree_retained".into()),
                retained_worktree: Some("/private/worktrees/task".into()),
                recovery_path: Some("/private/recovery/task.patch".into()),
                preservation_error: Some("failed to verify".repeat(1000)),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    #[test]
    fn bounded_fallback_preserves_recovery_status_and_complete_location() {
        let report = retained_report();
        let text = serialize_bounded_json(&report, 600);
        assert!(text.len() <= 600);
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["isolation"]["artifact_status"], "worktree_retained");
        assert_eq!(
            value["isolation"]["retained_worktree"],
            "/private/worktrees/task"
        );
        assert_eq!(
            value["isolation"]["recovery_path"],
            "/private/recovery/task.patch"
        );
    }
    #[test]
    fn oversized_recovery_path_is_explicitly_omitted_and_never_truncated() {
        let mut report = retained_report();
        report.isolation.as_mut().unwrap().retained_worktree = Some("long".repeat(3000).into());
        report.isolation.as_mut().unwrap().recovery_path = None;
        let text = serialize_bounded_json(&report, 300);
        assert!(text.len() <= 300);
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["isolation"]["artifact_status"], "worktree_retained");
        assert_eq!(value["isolation"]["recovery_details_omitted"], true);
        assert!(value["isolation"].get("retained_worktree").is_none());
    }
    #[test]
    fn human_receipt_distinguishes_private_recovery_and_inspection_patch() {
        let mut report = retained_report();
        let isolation = report.isolation.as_mut().unwrap();
        isolation.patch_path = Some("/reports/diagnostic.patch".into());
        let mut text = String::new();
        append_isolation_markdown(&mut text, isolation);
        assert!(text.starts_with("- **Artifact status**: `worktree_retained`"));
        assert!(text.contains("**Retained worktree**: `/private/worktrees/task`"));
        assert!(text.contains("**Private recovery artifact**"));
        assert!(text.contains("inspection only; do not apply"));
    }
}
