//! Orchestration for `gemlatch delegate` and `gemlatch task` subcommands.
pub mod attach;
mod batch;
mod cache;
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
    BatchTaskItem, StringOrVec, aggregate_batch_exit_code, batch_exit_code_priority,
    run_delegate_batch, serialize_bounded_batch_json,
};
pub use cache::parse_cache_ttl_sec;
pub use doctor::{DoctorCheck, DoctorCheckStatus, DoctorFormat, DoctorOptions, run_doctor};
pub use report::update_managed_full_report;
pub use report::{DelegateReport, FullDelegateReport, serialize_bounded_json};
pub use review::{CrossReviewSummary, parse_review_findings};
pub use session::is_specific_gemini_chat_url;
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

pub(crate) const GEMINI_APP_URL: &str = "https://gemini.google.com/app";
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
pub const DEFAULT_WAIT_IF_BUSY_SEC: u64 = 600;

fn default_wait_if_busy_sec() -> u64 {
    DEFAULT_WAIT_IF_BUSY_SEC
}

pub fn parse_wait_for_approval(flag: bool, env_val: Option<&str>) -> bool {
    flag || env_val.is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1"
            || trimmed.eq_ignore_ascii_case("true")
            || trimmed.eq_ignore_ascii_case("yes")
    })
}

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
}

impl DelegateError {
    pub fn new(kind: DelegateErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_sec: None,
        }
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
    pub web_model_candidates: Vec<String>,
    pub continue_chat: bool,
    pub force: bool,
    #[serde(default = "default_wait_if_busy_sec")]
    pub wait_if_busy_sec: u64,
    pub timeout_sec: u64,
    #[serde(default)]
    pub wait_for_approval: bool,
    pub approval_timeout_sec: u64,
    #[serde(default)]
    pub cache_ttl_sec: u64,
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

fn select_gemini_probe_tab<'a>(page_targets: &[&'a CdpTarget]) -> Option<&'a CdpTarget> {
    page_targets
        .iter()
        .find(|t| session::is_fresh_gemini_app_url(&t.url) || is_specific_gemini_chat_url(&t.url))
        .or_else(|| {
            page_targets
                .iter()
                .find(|t| t.url.contains("gemini.google.com"))
        })
        .copied()
}

pub async fn probe_cdp_status(
    cdp_port: u16,
    selectors_path: Option<&Path>,
) -> Result<CdpProbeResult, String> {
    let selectors = DomSelectors::load_optional(selectors_path).map_err(|err| err.to_string())?;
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
    let gemini_tab = select_gemini_probe_tab(&page_targets);
    let mut probe_result: Option<PageProbe> = None;
    let mut probe_error: Option<String> = None;
    if let Some(tab) = gemini_tab
        && let Some(ws_url) = &tab.web_socket_debugger_url
    {
        match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
            Ok(cdp) => match probe_page(&cdp, &selectors).await {
                Ok(probe) => probe_result = Some(probe),
                Err(err) => probe_error = Some(err.to_string()),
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

pub async fn run_task_submit(port: u16, opts: TaskSubmitOptions) -> i32 {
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

pub async fn run_workspace_writes(port: u16, paused: bool) -> i32 {
    match post_json::<Value>(
        port,
        "/local/writes",
        &json!({ "paused": paused }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            let verb = if paused {
                "pause-writes"
            } else {
                "resume-writes"
            };
            eprintln!("gemlatch workspace {verb}: {err}");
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
    value.to_string()
}

pub async fn run_delegate(opts: DelegateOptions) -> i32 {
    let format = opts.format;
    let max_stdout_bytes = opts.max_stdout_bytes;
    let result = if opts.managed.is_some() {
        Box::pin(worker::run_managed(opts)).await
    } else {
        Box::pin(execute_delegate_internal(opts)).await.map(Some)
    };
    match result {
        Ok(Some(report)) => {
            emit_report(&report, format, max_stdout_bytes);
            report.exit_code
        }
        Ok(None) => EXIT_COMPLETED,
        Err(err) => {
            eprintln!("gemlatch delegate: {}", err.message);
            if format == OutputFormat::Json {
                println!("{}", emit_error_json(&err));
            }
            err.kind.exit_code()
        }
    }
}
