//! Orchestration for `gemlatch delegate` and `gemlatch task` subcommands.
mod ask;
mod cdp_apply;
pub mod attach;
mod batch;
mod cache;
pub mod cleanup;
pub mod cdp_lease;
mod doctor;
mod monitor;
mod report;
mod review;
mod session;
mod watchdog;
mod worker;
pub mod worktree;

#[cfg(test)]
mod tests;

pub use batch::{
    BatchCliOptions, BatchDefaults, BatchDelegateReport, BatchItemCompact, BatchManifest,
    BatchTaskItem, DEFAULT_MAX_PARALLEL, MAX_PARALLEL_LIMIT, PreparedBatchSubmission, StringOrVec,
    TaskAccess, aggregate_batch_exit_code, batch_exit_code_priority,
    parse_preset_acceptance_command, prepare_batch_submission, run_delegate_batch,
    serialize_bounded_batch_json,
};
pub use cache::parse_cache_ttl_sec;
pub use cleanup::run_cleanup_chats;
pub use doctor::{DoctorCheck, DoctorCheckStatus, DoctorFormat, DoctorOptions, run_doctor};
pub use report::{DelegateReport, FullDelegateReport, serialize_bounded_json};
pub use report::{save_report_copy_result, update_managed_full_report};
pub use review::{CrossReviewSummary, parse_review_findings};
pub use ask::{AskOptions, parse_account_index, parse_ask_timeout_sec, run_ask};
pub use cdp_apply::parse_fallback_account;
pub use session::{
    gemini_app_url_for_account, gemini_tab_urls_match, gemini_url_account_index,
    is_specific_gemini_chat_url,
};
pub use worker::{run_delegate_worker, run_wait};

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::cdp::{CdpClient, CdpTarget, list_targets};
use crate::gemini_dom::{DomSelectors, PageProbe, probe_page};
use crate::local_http::{get_json, post_json};
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{TaskStatus, TaskTemplate};

use report::emit_report;
use watchdog::execute_delegate_internal;

pub(crate) const GEMINI_APP_URL: &str = "https://gemini.google.com/app?hl=en";
pub const MAX_COMPACT_REPORT_BYTES: usize = 3 * 1024;

pub const EXIT_COMPLETED: i32 = 0;
pub const EXIT_LOCAL_ERROR: i32 = 1;
pub const EXIT_FAILED: i32 = 2;
pub const EXIT_NEEDS_INPUT: i32 = 3;
pub const EXIT_NEEDS_HUMAN: i32 = 4;
pub const EXIT_TIMED_OUT: i32 = 5;
pub const EXIT_CANCELLED: i32 = 6;
pub const EXIT_COMPLETED_UNREPORTED: i32 = 7;
pub const EXIT_GATEWAY_UNREACHABLE: i32 = 10;
pub const EXIT_WORKSPACE_CONFLICT: i32 = 11;
pub const EXIT_CDP_UNAVAILABLE: i32 = 12;
pub const EXIT_GATE_MISMATCH: i32 = 13;
pub const EXIT_REVIEW_REJECTED: i32 = 14;
pub const EXIT_RATE_LIMITED: i32 = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelegateErrorKind {
    RateLimited,
    LocalError,
    GatewayUnreachable,
    WorkspaceConflict,
    CdpUnavailable,
    GateMismatch,
}

impl DelegateErrorKind {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::RateLimited => EXIT_RATE_LIMITED,
            Self::LocalError => EXIT_LOCAL_ERROR,
            Self::GatewayUnreachable => EXIT_GATEWAY_UNREACHABLE,
            Self::WorkspaceConflict => EXIT_WORKSPACE_CONFLICT,
            Self::CdpUnavailable => EXIT_CDP_UNAVAILABLE,
            Self::GateMismatch => EXIT_GATE_MISMATCH,
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::LocalError => "local_error",
            Self::GatewayUnreachable => "gateway_unreachable",
            Self::WorkspaceConflict => "workspace_conflict",
            Self::CdpUnavailable => "cdp_unavailable",
            Self::GateMismatch => "gate_mismatch",
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct DelegateError {
    pub kind: DelegateErrorKind,
    pub message: String,
    pub retry_after_sec: Option<u64>,
    pub send_phase: Option<String>,
}

impl DelegateError {
    pub fn new(kind: DelegateErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_sec: None,
            send_phase: None,
        }
    }

    pub fn with_send_phase(mut self, phase: impl Into<String>) -> Self {
        self.send_phase = Some(phase.into());
        self
    }
}

pub fn parse_web_model_candidates(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in values {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty()
                && !out
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(trimmed))
            {
                out.push(trimmed.to_owned());
            }
        }
    }
    out
}

pub fn parse_wait_for_approval(cli: bool, env_val: Option<&str>) -> bool {
    if cli {
        return true;
    }
    env_val.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub fn parse_delete_chat_after(cli: bool, env_val: Option<&str>) -> bool {
    parse_wait_for_approval(cli, env_val)
}

pub fn parse_timeout_sec(cli: Option<u64>, env_val: Option<&str>) -> u64 {
    if let Some(secs) = cli {
        return secs.max(5);
    }
    env_val
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(5, 86400))
        .unwrap_or(600)
}

fn environment_web_models() -> Vec<String> {
    std::env::var("GEMLATCH_WEB_MODEL")
        .map(|value| parse_web_model_candidates(&[value]))
        .unwrap_or_default()
}

pub fn exit_reason_for_code(code: i32) -> &'static str {
    match code {
        EXIT_COMPLETED => "completed",
        EXIT_FAILED => "failed",
        EXIT_NEEDS_INPUT => "needs_input",
        EXIT_NEEDS_HUMAN => "needs_human",
        EXIT_TIMED_OUT => "timed_out",
        EXIT_CANCELLED => "cancelled",
        EXIT_COMPLETED_UNREPORTED => "completed_unreported",
        EXIT_GATEWAY_UNREACHABLE => "gateway_unreachable",
        EXIT_WORKSPACE_CONFLICT => "workspace_conflict",
        EXIT_CDP_UNAVAILABLE => "cdp_unavailable",
        EXIT_GATE_MISMATCH => "gate_mismatch",
        EXIT_REVIEW_REJECTED => "review_rejected",
        EXIT_RATE_LIMITED => "rate_limited",
        _ => "local_error",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OutputFormat {
    Json,
    Markdown,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum TaskReasoning {
    Auto,
    Everyday,
    Deep,
}

impl TaskReasoning {
    pub fn web_model(self) -> &'static str {
        match self {
            Self::Auto | Self::Everyday => "Hydrogen",
            Self::Deep => "Neon",
        }
    }

    pub fn resolve(self, prompt: &str) -> Self {
        if self != Self::Auto {
            return self;
        }

        let prompt = prompt.to_lowercase();
        let strong_signals = [
            "系统设计",
            "架构",
            "重构",
            "性能优化",
            "安全审计",
            "漏洞",
            "并发",
            "竞态",
            "根因",
            "深度审阅",
            "全面审查",
            "多模块",
            "分布式",
            "system design",
            "architecture",
            "refactor",
            "performance optimization",
            "security audit",
            "vulnerability",
            "concurrency",
            "race condition",
            "root cause",
            "deep review",
            "deep audit",
            "comprehensive audit",
            "深度审计",
            "全面审计",
            "comprehensive review",
            "distributed",
        ];
        let work_signals = [
            "实现",
            "新增",
            "修复",
            "迁移",
            "implement",
            "feature",
            "fix",
            "migration",
            "integrate",
        ];
        let strong_score = strong_signals
            .iter()
            .filter(|signal| prompt.contains(**signal))
            .count();
        let work_score = work_signals
            .iter()
            .filter(|signal| prompt.contains(**signal))
            .count();
        let structured_steps = prompt
            .lines()
            .filter(|line| {
                let line = line.trim_start();
                line.starts_with("- ")
                    || line.starts_with("* ")
                    || line.starts_with("1. ")
                    || line.starts_with("2. ")
                    || line.starts_with("3. ")
            })
            .count();
        let score = strong_score * 2
            + usize::from(prompt.chars().count() > 1_200)
            + usize::from(structured_steps >= 3)
            + usize::from(work_score >= 2);

        if score >= 2 {
            Self::Deep
        } else {
            Self::Everyday
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DelegateOptions {
    pub prompt: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub acceptance_commands: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: u64,
    pub max_acceptance_retries: u32,
    pub template: Option<TaskTemplate>,
    pub context_files: Vec<String>,
    pub attachments: Vec<String>,
    pub attach_any: bool,
    pub review_feedback: Option<String>,
    pub port: u16,
    pub cdp_port: u16,
    pub mention: Option<String>,
    pub ui_mode: Option<String>,
    #[serde(default)]
    pub model_source: Option<String>,
    pub task_reasoning: Option<TaskReasoning>,
    pub web_model_candidates: Vec<String>,
    pub continue_chat: bool,
    #[serde(default)]
    pub tab_url: Option<String>,
    pub force: bool,
    pub timeout_sec: u64,
    #[serde(default)]
    pub wait_for_approval: bool,
    pub approval_timeout_sec: u64,
    #[serde(default)]
    pub cache_ttl_sec: u64,
    #[serde(default)]
    pub delete_chat_after: bool,
    pub nudge_once: bool,
    pub allow_text_sentinel: bool,
    pub format: OutputFormat,
    pub selectors_path: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub report_path: Option<PathBuf>,
    pub max_stdout_bytes: usize,
    pub cross_review: bool,
    pub review_model_candidates: Vec<String>,
    pub review_timeout_sec: u64,
    pub fail_on_review_blocker: bool,
    pub persist_session: bool,
    pub batch_id: Option<String>,
    pub batch_index: Option<usize>,
    pub allowed_write_globs: Vec<String>,
    pub forbidden_paths: Vec<String>,
    pub managed: Option<crate::runtime_state::ManagedTaskRequest>,
    pub detach: bool,
    #[doc(hidden)]
    pub lease_owner: Option<String>,
    #[serde(default)]
    pub allow_concurrent: bool,
    #[serde(default)]
    pub require_task_id: bool,
    #[serde(default)]
    pub base_head: Option<String>,
    #[serde(default)]
    pub launch_stagger_ms: u64,
    #[serde(default)]
    pub fallback_account: Option<u32>,
    #[serde(skip)]
    pub cancel_token: Option<tokio_util::sync::CancellationToken>,
    #[serde(skip)]
    pub dispatch_paused: Option<tokio_util::sync::CancellationToken>,
}

#[derive(Clone, Debug)]
pub struct TaskSubmitOptions {
    pub prompt: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub acceptance_commands: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: u64,
    pub max_acceptance_retries: u32,
    pub template: Option<TaskTemplate>,
    pub context_files: Vec<String>,
    pub review_feedback: Option<String>,
    pub force: bool,
}
pub fn exit_code_for_status(status: TaskStatus) -> i32 {
    match status {
        TaskStatus::Completed => EXIT_COMPLETED,
        TaskStatus::Failed => EXIT_FAILED,
        TaskStatus::NeedsInput => EXIT_NEEDS_INPUT,
        TaskStatus::NeedsHuman => EXIT_NEEDS_HUMAN,
        TaskStatus::TimedOut => EXIT_TIMED_OUT,
        TaskStatus::RateLimited => EXIT_RATE_LIMITED,
        TaskStatus::Cancelled => EXIT_CANCELLED,
        TaskStatus::CompletedUnreported => EXIT_COMPLETED_UNREPORTED,
        TaskStatus::Pending | TaskStatus::Claimed | TaskStatus::Running => EXIT_LOCAL_ERROR,
    }
}

pub fn exit_reason_for_status(status: TaskStatus) -> &'static str {
    exit_reason_for_code(exit_code_for_status(status))
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CdpTabInfo {
    pub id: String,
    pub title: String,
    pub url: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CdpProbeResult {
    pub ok: bool,
    pub cdp_port: u16,
    pub page_tabs: usize,
    pub gemini_tab_found: bool,
    pub gemini_tab: Option<CdpTabInfo>,
    pub probe: Option<PageProbe>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

fn gemini_url_path(url: &str) -> Option<&str> {
    if !session::is_gemini_host_url(url) {
        return None;
    }
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let path_and_query = match rest.find(['/', '?', '#']) {
        Some(idx) => &rest[idx..],
        None => "",
    };
    Some(path_and_query.split(['?', '#']).next().unwrap_or(""))
}

fn is_gemini_app_tab_url(url: &str) -> bool {
    let Some(path) = gemini_url_path(url) else {
        return false;
    };
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    matches!(segments.as_slice(), ["app", ..] | ["u", _, "app", ..])
}

fn is_non_usage_gemini_url(url: &str) -> bool {
    let Some(path) = gemini_url_path(url) else {
        return false;
    };
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    !matches!(segments.as_slice(), ["usage", ..] | ["u", _, "usage", ..])
}

pub(super) fn select_doctor_gemini_tab<'a>(
    page_targets: &[&'a CdpTarget],
) -> Option<&'a CdpTarget> {
    page_targets
        .iter()
        .copied()
        .find(|t| is_gemini_app_tab_url(&t.url))
        .or_else(|| {
            page_targets
                .iter()
                .copied()
                .find(|t| is_non_usage_gemini_url(&t.url))
        })
        .or_else(|| {
            page_targets
                .iter()
                .copied()
                .find(|t| session::is_gemini_host_url(&t.url))
        })
}

pub async fn probe_cdp_status(
    cdp_port: u16,
    selectors_path: Option<&Path>,
) -> Result<CdpProbeResult, String> {
    let selectors = DomSelectors::load_optional(selectors_path).map_err(|err| {
        crate::error_log::record_dom_error("probe_cdp", &err);
        err.to_string()
    })?;
    let targets = match list_targets(cdp_port, Duration::from_secs(3)).await {
        Ok(t) => t,
        Err(err) => {
            return Ok(CdpProbeResult {
                ok: false,
                cdp_port,
                page_tabs: 0,
                gemini_tab_found: false,
                gemini_tab: None,
                probe: None,
                error: Some(err.to_string()),
                hint: Some(format!(
                    "Start Chrome with --remote-debugging-port={cdp_port} and a dedicated --user-data-dir (required since Chrome 136)"
                )),
            });
        }
    };
    let page_targets: Vec<&CdpTarget> =
        targets.iter().filter(|t| t.target_type == "page").collect();
    let gemini_tab = select_doctor_gemini_tab(&page_targets);
    let mut probe_result: Option<PageProbe> = None;
    let mut probe_error: Option<String> = None;
    if let Some(tab) = gemini_tab
        && let Some(ws_url) = &tab.web_socket_debugger_url
    {
        match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
            Ok(cdp) => match probe_page(&cdp, &selectors).await {
                Ok(probe) => probe_result = Some(probe),
                Err(err) => {
                    crate::error_log::record_dom_error("probe_cdp", &err);
                    probe_error = Some(err.to_string());
                }
            },
            Err(err) => probe_error = Some(err.to_string()),
        }
    }
    Ok(CdpProbeResult {
        ok: probe_error.is_none(),
        cdp_port,
        page_tabs: page_targets.len(),
        gemini_tab_found: gemini_tab.is_some(),
        gemini_tab: gemini_tab.map(|t| CdpTabInfo {
            id: t.id.clone(),
            title: t.title.clone(),
            url: t.url.clone(),
        }),
        probe: probe_result,
        error: probe_error,
        hint: None,
    })
}

pub async fn run_probe_cdp(cdp_port: u16, selectors_path: Option<&Path>) -> i32 {
    match probe_cdp_status(cdp_port, selectors_path).await {
        Ok(res) => {
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            if res.ok { 0 } else { 1 }
        }
        Err(err) => {
            eprintln!("gemlatch task probe-cdp: {err}");
            1
        }
    }
}

pub async fn run_task_status(port: u16, task_id: Option<&str>) -> i32 {
    let path = match task_id {
        Some(id) => format!("/local/tasks/{id}"),
        None => "/local/tasks".to_owned(),
    };
    match get_json::<Value>(port, &path, Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task status: {err}");
            1
        }
    }
}

pub async fn run_task_cancel(port: u16, task_id: &str, abort_inflight: bool) -> i32 {
    let path = format!("/local/tasks/{task_id}/cancel");
    match post_json::<Value>(
        port,
        &path,
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task cancel: {err}");
            1
        }
    }
}

pub async fn run_batch_status(port: u16, batch_id: Option<&str>, summary: bool) -> i32 {
    let mut path = match batch_id {
        Some(id) => {
            if let Err(err) = crate::runtime_state::validate_batch_id(id) {
                eprintln!("gemlatch task batch-status: {err}");
                return 1;
            }
            format!("/local/batches/{id}")
        }
        None => "/local/batches".to_owned(),
    };
    if summary {
        path.push_str("?summary=true");
    }
    match get_json::<Value>(port, &path, Duration::from_secs(5)).await {
        Ok(mut val) if summary => {
            // Older gateways ignore the query and send the entire checkpoint.
            // Only print the summary fields, including on mixed-version installs.
            let records = match &mut val {
                Value::Array(records) => records.as_mut_slice(),
                record => std::slice::from_mut(record),
            };
            for record in records {
                use crate::runtime_state::{BatchCheckpoint, BatchSummary};
                let summary = if record.get("items").is_some() {
                    serde_json::from_value::<BatchCheckpoint>(record.take()).map(BatchSummary::from)
                } else {
                    serde_json::from_value::<BatchSummary>(record.take())
                };
                match summary.and_then(serde_json::to_value) {
                    Ok(value) => *record = value,
                    Err(err) => {
                        eprintln!("gemlatch task batch-status: invalid summary: {err}");
                        return 1;
                    }
                }
            }
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task batch-status: {err}");
            1
        }
    }
}

pub async fn run_batch_cancel(port: u16, batch_id: &str, abort_inflight: bool) -> i32 {
    if let Err(err) = crate::runtime_state::validate_batch_id(batch_id) {
        eprintln!("gemlatch task batch-cancel: {err}");
        return 1;
    }
    let path = format!("/local/batches/{batch_id}/cancel");
    match post_json::<Value>(
        port,
        &path,
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task batch-cancel: {err}");
            1
        }
    }
}

pub async fn run_task_submit(port: u16, opts: TaskSubmitOptions) -> i32 {
    if opts.template.is_some_and(TaskTemplate::is_read_only) && !opts.acceptance_commands.is_empty()
    {
        eprintln!("read-only task templates cannot run acceptance commands");
        return EXIT_LOCAL_ERROR;
    }
    match post_json::<Value>(
        port,
        "/local/tasks",
        &json!({
            "prompt": opts.prompt,
            "constraints": opts.constraints,
            "acceptance_criteria": opts.acceptance_criteria,
            "acceptance_commands": opts.acceptance_commands,
            "acceptance_cwd": opts.acceptance_cwd,
            "acceptance_timeout_sec": opts.acceptance_timeout_sec,
            "max_acceptance_retries": opts.max_acceptance_retries,
            "template": opts.template,
            "context_files": opts.context_files,
            "review_feedback": opts.review_feedback,
            "force": opts.force,
        }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task submit: {err}");
            1
        }
    }
}

pub async fn run_workspace_writes(port: u16, paused: bool) -> i32 {
    match post_json::<Value>(
        port,
        "/local/writes",
        &serde_json::json!({ "paused": paused }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(body) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&body).unwrap_or_else(|_| body.to_string())
            );
            0
        }
        Err(err) => {
            let cmd = if paused {
                "pause-writes"
            } else {
                "resume-writes"
            };
            eprintln!("gemlatch workspace {cmd}: {err}");
            1
        }
    }
}

pub async fn run_workspace_get(port: u16) -> i32 {
    match get_json::<Value>(port, "/local/workspace", Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch workspace get: {err}");
            1
        }
    }
}

pub async fn run_workspace_set(port: u16, path: &Path) -> i32 {
    if path.as_os_str().is_empty() || !path.is_dir() {
        eprintln!(
            "gemlatch workspace set: path must be a non-empty existing directory: {}",
            path.display()
        );
        return 1;
    }
    let canonical = match fs::canonicalize(path) {
        Ok(p) => strip_verbatim_prefix(p),
        Err(err) => {
            eprintln!(
                "gemlatch workspace set: cannot resolve {}: {err}",
                path.display()
            );
            return 1;
        }
    };
    match post_json::<Value>(
        port,
        "/local/workspace",
        &json!({ "root": canonical.display().to_string() }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch workspace set: {err}");
            1
        }
    }
}

pub fn emit_error_json(err: &DelegateError) -> String {
    let mut value = json!({
        "ok": false,
        "exit_code": err.kind.exit_code(),
        "reason": err.kind.reason(),
        "detail": err.message,
    });
    if let Some(retry) = err.retry_after_sec {
        value["retry_after_sec"] = retry.into();
    }
    if let Some(phase) = &err.send_phase {
        value["send_phase"] = phase.clone().into();
    }
    value.to_string()
}

fn is_transient_refusal_report(report: &DelegateReport) -> bool {
    if !report.changed_files.is_empty() {
        return false;
    }
    let text = format!(
        "{} {}",
        report.summary,
        report.web_reply_excerpt.as_deref().unwrap_or("")
    )
    .to_ascii_lowercase();
    text.contains("tool access unavailable")
        || text.contains("cannot access local files")
        || text.contains("don't have access to your local")
        || text.contains("do not have access to your local")
        || text.contains("unable to access tools")
        || text.contains("无法访问本地文件")
        || text.contains("没有权限访问本地")
}

fn should_failover_report(report: &DelegateReport) -> bool {
    report.status == TaskStatus::RateLimited
        || (matches!(
            report.status,
            TaskStatus::Failed | TaskStatus::NeedsHuman | TaskStatus::CompletedUnreported
        ) && is_transient_refusal_report(report))
}

async fn resolve_cache_workspace(opts: &DelegateOptions) -> Option<PathBuf> {
    if let Some(ws) = opts.workspace.as_deref() {
        return fs::canonicalize(ws).ok().map(strip_verbatim_prefix);
    }
    let health = get_json::<session::HealthResponse>(opts.port, "/health", Duration::from_secs(2))
        .await
        .ok()?;
    health
        .root
        .and_then(|r| fs::canonicalize(r).ok())
        .map(strip_verbatim_prefix)
}

async fn execute_with_model_failover(
    opts: DelegateOptions,
) -> Result<DelegateReport, DelegateError> {
    if opts.web_model_candidates.len() <= 1 || opts.continue_chat || opts.tab_url.is_some() {
        return Box::pin(execute_delegate_internal(opts)).await;
    }
    let mut remaining = opts.web_model_candidates.clone();
    let total = remaining.len();
    let mut attempt = 0usize;
    let mut last_report: Option<DelegateReport> = None;
    while !remaining.is_empty() {
        attempt += 1;
        let mut attempt_opts = opts.clone();
        attempt_opts.web_model_candidates = remaining.clone();
        if attempt > 1 {
            attempt_opts.task_reasoning = None;
            eprintln!(
                "[GemLatch] Model failover ({attempt}/{total}): retrying with candidates {:?}...",
                remaining
            );
        }
        match Box::pin(execute_delegate_internal(attempt_opts)).await {
            Ok(report) => {
                if remaining.len() > 1 && should_failover_report(&report) {
                    let failed = report
                        .web_model
                        .clone()
                        .unwrap_or_else(|| remaining[0].clone());
                    let prev_len = remaining.len();
                    remaining.retain(|m| !m.eq_ignore_ascii_case(&failed));
                    if remaining.len() == prev_len {
                        remaining.remove(0);
                    }
                    last_report = Some(report);
                    continue;
                }
                return Ok(report);
            }
            Err(err) => {
                if remaining.len() > 1
                    && matches!(
                        err.kind,
                        DelegateErrorKind::RateLimited | DelegateErrorKind::GateMismatch
                    )
                {
                    remaining.remove(0);
                    continue;
                }
                if let Some(prev) = last_report {
                    return Ok(prev);
                }
                return Err(err);
            }
        }
    }
    Ok(last_report.expect("at least one candidate ran"))
}


#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PrimaryBreakerState {
    pub consecutive_blank_stalls: u32,
    pub last_stall_unix: u64,
    pub open_until_unix: u64,
    pub last_reason: String,
}

fn parse_breaker_threshold_from(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(2, |v| v.clamp(1, 10))
}

fn parse_breaker_cooldown_sec_from(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(300)
}

fn primary_breaker_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let base = PathBuf::from(home).join(".gemlatch").join(".runtime");
        if std::fs::create_dir_all(&base).is_ok() {
            return base.join("primary_breaker.json");
        }
    }
    std::env::temp_dir().join("gemlatch-primary-breaker.json")
}

fn load_primary_breaker_state(path: &std::path::Path) -> PrimaryBreakerState {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return PrimaryBreakerState::default();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return PrimaryBreakerState::default();
    };
    PrimaryBreakerState {
        consecutive_blank_stalls: val["consecutive_blank_stalls"].as_u64().unwrap_or(0) as u32,
        last_stall_unix: val["last_stall_unix"].as_u64().unwrap_or(0),
        open_until_unix: val["open_until_unix"].as_u64().unwrap_or(0),
        last_reason: val["last_reason"].as_str().unwrap_or("").to_string(),
    }
}

fn save_primary_breaker_state(path: &std::path::Path, state: &PrimaryBreakerState) {
    let payload = json!({
        "consecutive_blank_stalls": state.consecutive_blank_stalls,
        "last_stall_unix": state.last_stall_unix,
        "open_until_unix": state.open_until_unix,
        "last_reason": state.last_reason,
    });
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, payload.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn breaker_should_skip_primary(state: &PrimaryBreakerState, now_unix: u64) -> bool {
    state.open_until_unix > now_unix
}

fn breaker_record_stall(
    state: &PrimaryBreakerState,
    now_unix: u64,
    threshold: u32,
    cooldown_sec: u64,
    reason: &str,
) -> PrimaryBreakerState {
    let count = state.consecutive_blank_stalls.saturating_add(1);
    let open_until_unix = if cooldown_sec > 0 && count >= threshold {
        now_unix.saturating_add(cooldown_sec)
    } else {
        state.open_until_unix
    };
    PrimaryBreakerState {
        consecutive_blank_stalls: count,
        last_stall_unix: now_unix,
        open_until_unix,
        last_reason: reason.to_string(),
    }
}

fn breaker_record_success() -> PrimaryBreakerState {
    PrimaryBreakerState::default()
}

pub async fn run_delegate(opts: DelegateOptions) -> i32 {
    let run_started = std::time::Instant::now();
    let work_deadline = watchdog::compute_work_deadline(run_started, watchdog::parse_total_budget_sec());
    let format = opts.format;
    let delete_chat_after = opts.delete_chat_after && !opts.continue_chat;
    let cleanup_cdp_port = opts.cdp_port;
    let fallback_is_read_only = opts.template.is_some_and(TaskTemplate::is_read_only);
    let fallback_request = opts
        .fallback_account
        .filter(|_| !opts.continue_chat && opts.managed.is_none())
        .map(|acct| {
            let workspace = opts
                .workspace
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let context_files = cdp_apply::resolve_context_paths(&workspace, &opts.context_files);
            cdp_apply::CdpApplyRequest {
                prompt: opts.prompt.clone(),
                constraints: opts.constraints.clone(),
                acceptance_criteria: opts.acceptance_criteria.clone(),
                acceptance_commands: opts.acceptance_commands.clone(),
                workspace,
                context_files,
                account: Some(acct),
                cdp_port: opts.cdp_port,
                tab_url: None,
                // Keep secondary account on its native default model (e.g. Helium) without switching primary Neon.
                web_model_candidates: Vec::new(),
                timeout_sec: opts.timeout_sec.min(300),
                delete_chat_after,
                keep_tab: false,
                format,
                selectors_path: opts.selectors_path.clone(),
                report_path: opts.report_path.clone(),
            }
        });
    let minimum = if opts.detach { 112 } else { 40 };
    if opts.max_stdout_bytes < minimum {
        eprintln!("--max-stdout-bytes must be at least {minimum} including the newline");
        return EXIT_LOCAL_ERROR;
    }
    let max_stdout_bytes = opts.max_stdout_bytes - 1;
    let cache_ctx = if opts.managed.is_none() && cache::is_cacheable(&opts) {
        resolve_cache_workspace(&opts).await.map(|ws| {
            let key = cache::compute_cache_key(&ws, &opts);
            (ws, key)
        })
    } else {
        None
    };
    if let Some((ref ws, ref key)) = cache_ctx
        && let Some(cached) = cache::load_cached_report(ws, key, opts.cache_ttl_sec)
    {
        eprintln!("[GemLatch] Read-only cache hit (key={})", &key[..12]);
        emit_report(&cached, format, max_stdout_bytes);
        return cached.exit_code;
    }
    let breaker_path = primary_breaker_path();
    let breaker_threshold =
        parse_breaker_threshold_from(std::env::var("GEMLATCH_PRIMARY_BREAKER_THRESHOLD").ok().as_deref());
    let breaker_cooldown_sec = parse_breaker_cooldown_sec_from(
        std::env::var("GEMLATCH_PRIMARY_BREAKER_COOLDOWN_SEC").ok().as_deref(),
    );
    let now_unix = crate::runtime_state::unix_now();
    let breaker_state = load_primary_breaker_state(&breaker_path);
    if breaker_cooldown_sec > 0
        && breaker_should_skip_primary(&breaker_state, now_unix)
        && let Some(mut req) = fallback_request.clone()
    {
        if let Some(wd) = work_deadline {
            let remaining = wd.saturating_duration_since(std::time::Instant::now()).as_secs();
            req.timeout_sec = req.timeout_sec.min(remaining.max(30));
        }
        let acct = req.account.unwrap_or(1);
        watchdog::emit_phase_event(
            "breaker_skip",
            Some(acct),
            None,
            run_started.elapsed().as_millis() as u64,
            Some(&format!(
                "open_until={},stalls={},reason={}",
                breaker_state.open_until_unix,
                breaker_state.consecutive_blank_stalls,
                breaker_state.last_reason
            )),
        );
        eprintln!(
            "[GemLatch] Primary account /u/0/ circuit breaker open until {} (stalls={}); routing directly to /u/{acct}/...",
            breaker_state.open_until_unix, breaker_state.consecutive_blank_stalls
        );
        if fallback_is_read_only {
            return Box::pin(run_ask(AskOptions {
                prompt: req.prompt,
                context_files: req.context_files,
                account: req.account,
                cdp_port: req.cdp_port,
                tab_url: None,
                web_model_candidates: Vec::new(),
                timeout_sec: req.timeout_sec,
                delete_chat_after: req.delete_chat_after,
                keep_tab: false,
                format: req.format,
                selectors_path: req.selectors_path,
                apply: false,
                workspace: None,
                acceptance_commands: Vec::new(),
                report_path: req.report_path,
            }))
            .await;
        }
        return Box::pin(cdp_apply::run_cdp_apply_flow(req)).await;
    }

    let result = if opts.managed.is_some() {
        Box::pin(worker::run_managed(opts)).await
    } else {
        Box::pin(execute_with_model_failover(opts)).await.map(Some)
    };
    match result {
        Ok(Some(report)) => {
            let primary_zero_work_failure = report.exit_code == EXIT_TIMED_OUT
                || (report.exit_code == EXIT_FAILED && report.mcp_tool_calls == 0);
            if primary_zero_work_failure {
                let next_state = breaker_record_stall(
                    &breaker_state,
                    crate::runtime_state::unix_now(),
                    breaker_threshold,
                    breaker_cooldown_sec,
                    if report.exit_code == EXIT_TIMED_OUT {
                        "timed_out_zero_mcp"
                    } else {
                        "failed_zero_mcp"
                    },
                );
                save_primary_breaker_state(&breaker_path, &next_state);
            } else if report.exit_code == EXIT_COMPLETED || report.mcp_tool_calls > 0 {
                if breaker_state.consecutive_blank_stalls > 0 || breaker_state.open_until_unix > 0 {
                    save_primary_breaker_state(&breaker_path, &breaker_record_success());
                }
            }
            if primary_zero_work_failure
                && let Some(mut req) = fallback_request
            {
                if let Some(wd) = work_deadline {
                    let remaining = wd.saturating_duration_since(std::time::Instant::now()).as_secs();
                    if remaining < 30 {
                        eprintln!(
                            "[GemLatch] Remaining total budget ({remaining}s) is too low for secondary fallback; exiting cleanly."
                        );
                        emit_report(&report, format, max_stdout_bytes);
                        return report.exit_code;
                    }
                    req.timeout_sec = req.timeout_sec.min(remaining);
                }
                let acct = req.account.unwrap_or(1);
                watchdog::emit_phase_event(
                    "fallback_started",
                    Some(acct),
                    report.chat_url.as_deref(),
                    run_started.elapsed().as_millis() as u64,
                    Some(&format!(
                        "mode={},primary_exit={}",
                        if fallback_is_read_only { "ask" } else { "apply" },
                        report.exit_code
                    )),
                );
                if fallback_is_read_only {
                    eprintln!(
                        "[GemLatch] Primary account failed/timed out with 0 MCP calls (exit_code={}); falling back to secondary account /u/{acct}/ pure-CDP read-only ask...",
                        report.exit_code
                    );
                    return Box::pin(run_ask(AskOptions {
                        prompt: req.prompt,
                        context_files: req.context_files,
                        account: req.account,
                        cdp_port: req.cdp_port,
                        tab_url: None,
                        web_model_candidates: Vec::new(),
                        timeout_sec: req.timeout_sec,
                        delete_chat_after: req.delete_chat_after,
                        keep_tab: false,
                        format: req.format,
                        selectors_path: req.selectors_path,
                        apply: false,
                        workspace: None,
                        acceptance_commands: Vec::new(),
                        report_path: req.report_path,
                    }))
                    .await;
                }
                eprintln!(
                    "[GemLatch] Primary account failed/timed out with 0 MCP calls (exit_code={}); falling back to secondary account /u/{acct}/ pure-CDP apply mode...",
                    report.exit_code
                );
                return Box::pin(cdp_apply::run_cdp_apply_flow(req)).await;
            }
            if report.exit_code == EXIT_COMPLETED
                && let Some((ref ws, ref key)) = cache_ctx
            {
                cache::store_cached_report(ws, key, &report);
            }
            if report.exit_code == EXIT_COMPLETED
                && delete_chat_after
                && let Some(ref chat_url) = report.chat_url
            {
                match cleanup::delete_chat_after_delegate(cleanup_cdp_port, chat_url).await {
                    Ok(cleanup::DeleteChatOutcome::Deleted) => {
                        eprintln!("[GemLatch] Deleted Gemini chat after completion.");
                        if let Some(ref tid) = report.target_id {
                            watchdog::close_leaked_tab_if_safe(cleanup_cdp_port, tid).await;
                        }
                    }
                    Ok(cleanup::DeleteChatOutcome::NotFoundInSidebar) => {}
                    Err(err) => {
                        eprintln!("[GemLatch] Post-task chat cleanup skipped: {err}");
                    }
                }
            }
            watchdog::emit_phase_event(
                "completed",
                Some(0),
                report.chat_url.as_deref(),
                run_started.elapsed().as_millis() as u64,
                Some(&format!("exit_code={}", report.exit_code)),
            );
            emit_report(&report, format, max_stdout_bytes);
            report.exit_code
        }
        Ok(None) => EXIT_COMPLETED,
        Err(err) => {
            if matches!(err.kind, DelegateErrorKind::RateLimited) {
                let next_state = breaker_record_stall(
                    &breaker_state,
                    crate::runtime_state::unix_now(),
                    breaker_threshold,
                    breaker_cooldown_sec,
                    "rate_limited",
                );
                save_primary_breaker_state(&breaker_path, &next_state);
            }
            if matches!(err.kind, DelegateErrorKind::RateLimited)
                && let Some(mut req) = fallback_request
            {
                if let Some(wd) = work_deadline {
                    let remaining = wd.saturating_duration_since(std::time::Instant::now()).as_secs();
                    if remaining < 30 {
                        eprintln!(
                            "[GemLatch] Remaining total budget ({remaining}s) is too low for secondary fallback after rate limit; exiting cleanly."
                        );
                        eprintln!("gemlatch delegate: {}", err.message);
                        if format == OutputFormat::Json {
                            let detail = emit_error_json(&err);
                            println!("{detail}");
                        }
                        return err.kind.exit_code();
                    }
                    req.timeout_sec = req.timeout_sec.min(remaining);
                }
                let acct = req.account.unwrap_or(1);
                if fallback_is_read_only {
                    eprintln!(
                        "[GemLatch] Primary account rate-limited; falling back to secondary account /u/{acct}/ pure-CDP read-only ask..."
                    );
                    return Box::pin(run_ask(AskOptions {
                        prompt: req.prompt,
                        context_files: req.context_files,
                        account: req.account,
                        cdp_port: req.cdp_port,
                        tab_url: None,
                        web_model_candidates: Vec::new(),
                        timeout_sec: req.timeout_sec,
                        delete_chat_after: req.delete_chat_after,
                        keep_tab: false,
                        format: req.format,
                        selectors_path: req.selectors_path,
                        apply: false,
                        workspace: None,
                        acceptance_commands: Vec::new(),
                        report_path: req.report_path,
                    }))
                    .await;
                }
                eprintln!(
                    "[GemLatch] Primary account rate-limited; falling back to secondary account /u/{acct}/ pure-CDP apply mode..."
                );
                return Box::pin(cdp_apply::run_cdp_apply_flow(req)).await;
            }
            eprintln!("gemlatch delegate: {}", err.message);
            if format == OutputFormat::Json {
                let detail = emit_error_json(&err);
                if detail.len() <= max_stdout_bytes {
                    println!("{detail}");
                } else {
                    println!(
                        "{{\"exit_code\":{},\"truncated\":true}}",
                        err.kind.exit_code()
                    );
                }
            }
            err.kind.exit_code()
        }
    }
}

#[cfg(test)]
mod breaker_tests {
    use super::{
        PrimaryBreakerState, breaker_record_stall, breaker_record_success,
        breaker_should_skip_primary, parse_breaker_cooldown_sec_from,
        parse_breaker_threshold_from,
    };

    #[test]
    fn primary_breaker_opens_after_threshold_and_resets_on_success() {
        assert_eq!(parse_breaker_threshold_from(None), 2);
        assert_eq!(parse_breaker_threshold_from(Some("0")), 1);
        assert_eq!(parse_breaker_cooldown_sec_from(None), 300);
        assert_eq!(parse_breaker_cooldown_sec_from(Some("0")), 0);

        let s0 = PrimaryBreakerState::default();
        assert!(!breaker_should_skip_primary(&s0, 1000));

        let s1 = breaker_record_stall(&s0, 1000, 2, 300, "blank_stall");
        assert_eq!(s1.consecutive_blank_stalls, 1);
        assert!(!breaker_should_skip_primary(&s1, 1001));

        let s2 = breaker_record_stall(&s1, 1010, 2, 300, "blank_stall");
        assert_eq!(s2.consecutive_blank_stalls, 2);
        assert_eq!(s2.open_until_unix, 1310);
        assert!(breaker_should_skip_primary(&s2, 1200));
        assert!(!breaker_should_skip_primary(&s2, 1310));

        let reset = breaker_record_success();
        assert_eq!(reset.consecutive_blank_stalls, 0);
        assert_eq!(reset.open_until_unix, 0);
    }
}
