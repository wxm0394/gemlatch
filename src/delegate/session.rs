use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::NamedTempFile;

use crate::cdp::{CdpClient, CdpTarget, close_tab, open_tab};
use crate::gemini_dom::{DomError, DomSelectors, probe_page};
use crate::local_http::{LocalHttpError, post_json};
use crate::task_bus::{McpHeartbeat, TaskRecord, TaskStatus};

use super::{DelegateError, DelegateErrorKind, GEMINI_APP_URL};

const SESSION_REL_PATH: &str = ".mcp-trash/delegate-session.json";
const DEFAULT_MAX_GEMINI_HISTORY_TABS: usize = 2;

pub(super) fn parse_max_gemini_history_tabs(raw: Option<&str>) -> usize {
    raw.and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_GEMINI_HISTORY_TABS)
}

pub(super) fn select_stale_gemini_tab_ids(
    targets: &[CdpTarget],
    protect_target_id: Option<&str>,
    max_keep: usize,
) -> Vec<String> {
    if max_keep == 0 {
        return Vec::new();
    }
    let mut kept = 0usize;
    let mut to_close = Vec::new();
    for t in targets {
        if t.target_type != "page" || !is_specific_gemini_chat_url(&t.url) {
            continue;
        }
        if protect_target_id.is_some_and(|id| id == t.id) {
            continue;
        }
        if kept < max_keep {
            kept += 1;
        } else {
            to_close.push(t.id.clone());
        }
    }
    to_close
}

#[derive(Clone, Debug, Default)]
pub(super) struct WebSessionMeta {
    pub(super) ui_mode: Option<String>,
    pub(super) web_model: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct DelegateSession {
    pub(super) target_id: String,
    pub(super) chat_url: String,
    pub(super) mentioned_app: Option<String>,
    #[serde(default)]
    pub(super) ui_mode: Option<String>,
    #[serde(default)]
    pub(super) web_model: Option<String>,
    pub(super) updated_at: String,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub(super) struct HealthResponse {
    pub(super) status: String,
    #[serde(default)]
    pub(super) version: Option<String>,
    #[serde(default)]
    pub(super) tools: Option<usize>,
    pub(super) delegate: Option<bool>,
    #[serde(default)]
    pub(super) redaction: Option<bool>,
    pub(super) root: Option<String>,
    #[serde(default)]
    pub(super) fs_mode: Option<String>,
    #[serde(default)]
    pub(super) active_task_id: Option<String>,
    #[serde(default)]
    pub(super) in_flight_calls: usize,
    #[serde(default)]
    pub(super) isolation_lease: Option<Value>,
}

impl HealthResponse {
    pub(super) fn is_busy(&self) -> bool {
        self.active_task_id.is_some() || self.in_flight_calls > 0 || self.isolation_lease.is_some()
    }
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub(super) struct SubmitResponse {
    pub(super) task_id: String,
    pub(super) seq: u64,
    #[serde(default)]
    pub(super) report_path: Option<PathBuf>,
    #[serde(default)]
    pub(super) root: Option<PathBuf>,
    #[serde(default)]
    pub(super) isolation_branch: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct TaskEnvelope {
    pub(super) task: TaskRecord,
    pub(super) mcp_heartbeat: McpHeartbeat,
    pub(super) seq: u64,
    #[serde(default)]
    pub(super) delegate_report: Option<super::DelegateReport>,
    pub(super) ledger_summary: Option<String>,
}

pub(super) struct FinalizeRemoteInput<'a> {
    pub(super) status: TaskStatus,
    pub(super) summary: Option<&'a str>,
    pub(super) changed_files: &'a [String],
    pub(super) verification: Option<&'a str>,
    pub(super) blockers: &'a [String],
    pub(super) questions: &'a [String],
    pub(super) risk_points: &'a [String],
    pub(super) abort_inflight: bool,
    pub(super) approval_card: bool,
}

impl<'a> FinalizeRemoteInput<'a> {
    pub(super) fn new(status: TaskStatus, summary: &'a str) -> Self {
        Self {
            status,
            summary: Some(summary),
            changed_files: &[],
            verification: None,
            blockers: &[],
            questions: &[],
            risk_points: &[],
            abort_inflight: false,
            approval_card: false,
        }
    }
}

pub(super) fn classify_http_error(err: &LocalHttpError, context: &str) -> DelegateError {
    match err {
        LocalHttpError::HttpStatus { status: 409, body } => DelegateError::new(
            DelegateErrorKind::WorkspaceConflict,
            format!("{context}: HTTP 409: {body}"),
        ),
        LocalHttpError::HttpStatus { status: 403, body } => DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("{context}: HTTP 403: {body}"),
        ),
        LocalHttpError::HttpStatus { status: 400, body } => DelegateError::new(
            DelegateErrorKind::LocalError,
            format!("{context}: HTTP 400: {body}"),
        ),
        _ => DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("{context}: {err}"),
        ),
    }
}

pub(super) fn classify_dom_error(err: DomError) -> DelegateError {
    let kind = match &err {
        DomError::UiModeMismatch { .. }
        | DomError::ModelMismatch { .. }
        | DomError::ModelCandidatesMismatch { .. } => DelegateErrorKind::GateMismatch,
        DomError::Selectors(_) => DelegateErrorKind::LocalError,
        DomError::Cdp(_)
        | DomError::InputNotFound
        | DomError::SendFailed(_)
        | DomError::ApprovalRequired { .. }
        | DomError::AttachmentFailed(_) => DelegateErrorKind::CdpUnavailable,
    };
    DelegateError::new(kind, err.to_string())
}

pub fn is_specific_gemini_chat_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host = authority.split(':').next().unwrap_or("");
    if !host.eq_ignore_ascii_case("gemini.google.com") {
        return false;
    }
    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["app", id] => !id.is_empty(),
        ["u", user_idx, "app", id] => {
            !user_idx.is_empty() && user_idx.bytes().all(|b| b.is_ascii_digit()) && !id.is_empty()
        }
        _ => false,
    }
}

pub fn is_fresh_gemini_app_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host = authority.split(':').next().unwrap_or("");
    if !host.eq_ignore_ascii_case("gemini.google.com") {
        return false;
    }
    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["app"] => true,
        ["u", user_idx, "app"] => {
            !user_idx.is_empty() && user_idx.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    }
}

pub(super) fn maybe_update_session_chat_url(
    persist_session: bool,
    workspace_root: Option<&Path>,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
    candidate_url: &str,
) {
    if !is_specific_gemini_chat_url(candidate_url) || candidate_url == *last_saved_url {
        return;
    }
    session.chat_url = candidate_url.to_owned();
    session.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    if persist_session && let Some(root) = workspace_root {
        let _ = save_session(root, session);
    }
    *last_saved_url = candidate_url.to_owned();
}

pub(super) async fn refresh_final_chat_url(
    persist_session: bool,
    cdp: &CdpClient,
    current_url: &mut String,
    workspace_root: Option<&Path>,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
) {
    if is_specific_gemini_chat_url(current_url) {
        maybe_update_session_chat_url(
            persist_session,
            workspace_root,
            session,
            last_saved_url,
            current_url,
        );
        return;
    }
    if let Ok(Ok(val)) = tokio::time::timeout(
        Duration::from_millis(800),
        cdp.eval_json("location.href || ''"),
    )
    .await
        && let Some(fresh_url) = val.as_str()
        && !fresh_url.is_empty()
        && is_specific_gemini_chat_url(fresh_url)
    {
        *current_url = fresh_url.to_owned();
        maybe_update_session_chat_url(
            persist_session,
            workspace_root,
            session,
            last_saved_url,
            fresh_url,
        );
    }
}

pub(super) fn is_unhealthy_landing_title(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    lower.contains("unavailable")
        || lower.contains("something went wrong")
        || lower.contains("try again")
        || lower.contains("error")
}

pub(super) async fn select_or_open_tab(
    cdp_port: u16,
    targets: &[CdpTarget],
    session: Option<&DelegateSession>,
    continue_chat: bool,
    selectors: &DomSelectors,
) -> Result<(CdpTarget, bool, bool), String> {
    let pages: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
        .collect();
    if continue_chat {
        if let Some(sess) = session
            && let Some(found) = pages
                .iter()
                .find(|t| t.id == sess.target_id || t.url == sess.chat_url)
        {
            return Ok(((*found).clone(), true, false));
        }
        return Err(
            "no matching previous delegate session tab found for --continue; start a fresh chat with --new-chat".into(),
        );
    }
    // Best-effort prune excess historical `/app/<id>` tabs so Brave/Chrome does not
    // accumulate dozens of heavy Gemini chats and starve new tab rendering.
    let max_keep =
        parse_max_gemini_history_tabs(std::env::var("GEMLATCH_MAX_GEMINI_TABS").ok().as_deref());
    let stale_ids =
        select_stale_gemini_tab_ids(targets, session.map(|s| s.target_id.as_str()), max_keep);
    for stale_id in stale_ids {
        let _ = close_tab(cdp_port, &stale_id, Duration::from_secs(2)).await;
    }

    // Reuse an already-hydrated idle fresh `/app` landing tab when available to avoid
    // cold-booting heavy Gemini landing pages and piling up orphan tabs.
    // Evict unhealthy/frozen `/app` tabs (e.g. "Tool Access Unavailable" or missing model).
    for candidate in pages.iter().filter(|t| is_fresh_gemini_app_url(&t.url)) {
        if is_unhealthy_landing_title(&candidate.title) {
            let _ = close_tab(cdp_port, &candidate.id, Duration::from_secs(2)).await;
            continue;
        }
        let Some(ws_url) = candidate.web_socket_debugger_url.as_deref() else {
            continue;
        };
        let Ok(cdp) = CdpClient::connect(ws_url, Duration::from_secs(2)).await else {
            continue;
        };
        let Ok(Ok(probe)) =
            tokio::time::timeout(Duration::from_secs(2), probe_page(&cdp, selectors)).await
        else {
            let _ = close_tab(cdp_port, &candidate.id, Duration::from_secs(2)).await;
            continue;
        };
        let url_ok = probe.url.is_empty() || is_fresh_gemini_app_url(&probe.url);
        let model_loaded = probe
            .web_model
            .as_deref()
            .is_some_and(|m| !m.trim().is_empty());
        if url_ok
            && probe.input_ready
            && model_loaded
            && probe.reply_count == 0
            && !probe.generating
            && !probe.approval_card_visible
            && !probe.login_redirect
            && !probe.captcha_required
            && !probe.rate_limited
        {
            return Ok(((*candidate).clone(), false, false));
        }
        if !model_loaded && probe.reply_count == 0 && !probe.generating {
            let _ = close_tab(cdp_port, &candidate.id, Duration::from_secs(2)).await;
        }
    }
    open_tab(cdp_port, GEMINI_APP_URL, Duration::from_secs(5))
        .await
        .map(|tab| (tab, false, true))
        .map_err(|e| format!("failed to open Gemini tab via CDP: {e}"))
}

pub(super) async fn cancel_remote(
    port: u16,
    task_id: &str,
    abort_inflight: bool,
) -> Result<(), String> {
    post_json::<Value>(
        port,
        &format!("/local/tasks/{task_id}/cancel"),
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(3),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(super) async fn finalize_remote(
    port: u16,
    task_id: &str,
    input: FinalizeRemoteInput<'_>,
) -> Result<(), String> {
    let mut payload = json!({
        "status": input.status,
        "summary": input.summary,
        "changed_files": input.changed_files,
        "verification": input.verification,
        "blockers": input.blockers,
        "questions": input.questions,
        "risk_points": input.risk_points,
        "abort_inflight": input.abort_inflight,
    });
    if input.approval_card {
        payload["approval_card"] = Value::Bool(true);
    }
    post_json::<Value>(
        port,
        &format!("/local/tasks/{task_id}/finalize"),
        &payload,
        Duration::from_secs(3),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn session_path(root: &Path) -> Option<PathBuf> {
    let trash = root.join(".mcp-trash");
    let file = root.join(SESSION_REL_PATH);
    for p in [&trash, &file] {
        if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
    }
    Some(file)
}

pub(super) fn load_session(root: &Path) -> Option<DelegateSession> {
    let path = session_path(root)?;
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub(super) fn save_session(root: &Path, session: &DelegateSession) -> Result<(), String> {
    let path = session_path(root).ok_or_else(|| "unsafe session storage path".to_owned())?;
    let parent = path.parent().ok_or_else(|| "missing parent".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut temp = NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    temp.write_all(&serde_json::to_vec_pretty(session).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(&path).map_err(|e| e.error.to_string())?;
    Ok(())
}
