use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

use crate::cdp::{CdpClient, CdpTarget, activate_tab, close_tab, list_targets};
use crate::gemini_dom::{
    DomError, DomSelectors, PageProbe, SentinelDone, attach_files, ensure_ui_mode,
    ensure_web_model_candidates, extract_nonce_result, parse_sentinel, probe_unblocked_page,
    read_last_reply, send_follow_up, send_prompt, ui_mode_matches, web_model_matches,
};
use crate::local_http::{LocalHttpError, get_json, post_json};
use crate::redact::{Redactor, TextKind};
use crate::sandbox::{ReadRootSpec, strip_verbatim_prefix};
use crate::task_bus::{McpHeartbeat, ReportStatus, TaskStatus, TaskTemplate, result_delimiters};

use super::attach::{AttachmentPolicy, WorkspaceInfoResponse, resolve_attachments};

use super::monitor::{Observation, observe_page, observe_reply, observe_task};
use super::report::{
    DelegateReport, ReportAssemblyInput, ReportContext, ReportPersistence,
    assemble_and_persist_reports, build_final_report, build_human_report, compute_git_diff_stat,
    has_partial_output, update_persisted_full_report,
};
use super::review::run_cross_review;
use super::session::{
    DelegateSession, FinalizeRemoteInput, HealthResponse, SubmitResponse, TaskEnvelope,
    WebSessionMeta, cancel_remote, classify_dom_error, classify_http_error, finalize_remote,
    is_specific_gemini_chat_url, load_session, maybe_update_session_chat_url,
    refresh_final_chat_url, save_session, select_or_open_tab,
};
use super::{
    DelegateError, DelegateErrorKind, DelegateOptions, EXIT_NEEDS_HUMAN, EXIT_REVIEW_REJECTED,
    exit_reason_for_code,
};

const DEFAULT_READY_TIMEOUT_SEC: u64 = 60;
const BUSY_POLL_INTERVAL: Duration = Duration::from_secs(2);

fn is_http_conflict(err: &LocalHttpError) -> bool {
    matches!(err, LocalHttpError::HttpStatus { status: 409, .. })
}

pub(super) async fn wait_for_gateway_idle(
    port: u16,
    deadline: Instant,
    poll_interval: Duration,
    last_409_err: DelegateError,
) -> Result<HealthResponse, DelegateError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(last_409_err);
    }
    let remaining = deadline.saturating_duration_since(now);
    eprintln!(
        "[GemLatch] Gateway busy (HTTP 409); waiting in queue until active task finishes (up to {}s remaining)...",
        remaining.as_secs().max(1)
    );
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(last_409_err);
        }
        let sleep_for = poll_interval.min(deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_for).await;
        match get_json::<HealthResponse>(port, "/health", Duration::from_secs(3)).await {
            Ok(h) if h.status == "ok" => {
                if !h.is_busy() {
                    return Ok(h);
                }
            }
            Ok(_) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::GatewayUnreachable,
                    format!("gateway on port {port} is not healthy while waiting in queue"),
                ));
            }
            Err(err) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::GatewayUnreachable,
                    format!(
                        "cannot reach gateway on 127.0.0.1:{port} while waiting in queue: {err}"
                    ),
                ));
            }
        }
    }
}

pub(super) fn parse_ready_timeout_secs(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_READY_TIMEOUT_SEC)
        .clamp(1, 300)
}

fn resolve_ready_timeout() -> Duration {
    Duration::from_secs(parse_ready_timeout_secs(
        std::env::var("GEMLATCH_READY_TIMEOUT_SEC").ok().as_deref(),
    ))
}

struct DelegatePage<'a> {
    opts: &'a DelegateOptions,
    cdp: CdpClient,
    selectors: &'a DomSelectors,
    task_id: &'a str,
    current_url: String,
    web_meta: WebSessionMeta,
    workspace_root: Option<&'a Path>,
    validated_attachments: &'a [PathBuf],
    redactor: &'a Redactor,
    started: Instant,
}

#[derive(Clone, Copy)]
enum HumanBlock {
    ApprovalCard,
    Login,
    Captcha,
    RateLimited(u64),
}

impl HumanBlock {
    fn from_probe(probe: &PageProbe) -> Option<Self> {
        if probe.approval_card_visible {
            Some(Self::ApprovalCard)
        } else if probe.login_redirect {
            Some(Self::Login)
        } else if probe.captcha_required {
            Some(Self::Captcha)
        } else if probe.rate_limited {
            Some(Self::RateLimited(
                probe
                    .retry_after_sec
                    .unwrap_or(crate::runtime_state::DEFAULT_RETRY_AFTER_SEC),
            ))
        } else {
            None
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::ApprovalCard => "Gemini Web is showing an Allow/Deny approval card in Chrome.",
            Self::Login => "Chrome redirected to Google login. Sign in to Gemini Web and retry.",
            Self::Captcha => "Gemini Web displayed a captcha. Resolve it in Chrome.",
            Self::RateLimited(_) => "Gemini Web reached the selected model's rate limit.",
        }
    }
}

enum StartError {
    NeedsHuman {
        block: HumanBlock,
        url: String,
        last_reply_preview: String,
    },
    Delegate(DelegateError),
}

impl StartError {
    fn from_dom(err: DomError) -> Self {
        match err {
            DomError::ApprovalRequired {
                url,
                last_reply_preview,
            } => Self::NeedsHuman {
                block: HumanBlock::ApprovalCard,
                url,
                last_reply_preview,
            },
            _ => Self::Delegate(classify_dom_error(err)),
        }
    }
}

impl DelegatePage<'_> {
    fn report_context<'a>(&'a self, envelope: Option<&'a TaskEnvelope>) -> ReportContext<'a> {
        ReportContext {
            task_id: self.task_id,
            started: self.started,
            chat_url: Some(self.current_url.clone()),
            web_meta: &self.web_meta,
            requested_models: &self.opts.web_model_candidates,
            envelope,
            workspace_root: self.workspace_root,
            report_path_override: self.opts.report_path.as_deref(),
            redactor: self.redactor,
        }
    }

    async fn capture_reply(&self, fallback: &str) -> String {
        match read_last_reply(&self.cdp, self.selectors).await {
            Ok(reply) if !reply.is_empty() => reply,
            _ => fallback.to_owned(),
        }
    }

    async fn cdp_monitor_error(&self, err: DomError) -> DelegateError {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            cancel_remote(self.opts.port, self.task_id, false),
        )
        .await;
        classify_dom_error(err)
    }

    fn session(&self, target_id: String) -> DelegateSession {
        DelegateSession {
            target_id,
            chat_url: self.current_url.clone(),
            mentioned_app: self.opts.mention.clone(),
            ui_mode: self.web_meta.ui_mode.clone(),
            web_model: self.web_meta.web_model.clone(),
            updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        }
    }

    async fn finish_human(
        &self,
        envelope: Option<&TaskEnvelope>,
        block: HumanBlock,
        reply_preview: &str,
    ) -> DelegateReport {
        if let HumanBlock::RateLimited(retry) = block {
            let model = self
                .web_meta
                .web_model
                .as_deref()
                .or_else(|| self.opts.web_model_candidates.first().map(String::as_str))
                .unwrap_or("*");
            let _ = post_json::<Value>(
                self.opts.port,
                "/local/models/cooldowns",
                &json!({"model": model, "retry_after_sec": retry}),
                Duration::from_secs(4),
            )
            .await;
            let reason = block.reason();
            let _ = finalize_remote(
                self.opts.port,
                self.task_id,
                FinalizeRemoteInput::new(TaskStatus::RateLimited, reason),
            )
            .await;
            let mut report = build_final_report(
                &self.report_context(envelope),
                TaskStatus::RateLimited,
                Some(self.capture_reply(reply_preview).await),
                Some(reason.into()),
            );
            report.retry_after_sec = Some(retry);
            update_persisted_full_report(&mut report);
            return report;
        }
        let approval_card = matches!(block, HumanBlock::ApprovalCard);
        if approval_card {
            eprintln!(
                "\x07[GemLatch] Action required: Gemini Web is showing an Allow/Deny approval card. Switch to the debug Chrome window to approve or deny."
            );
            notify_approval_required();
        }
        let reason = block.reason();
        let blockers = [reason.to_owned()];
        let (_, reply) = tokio::join!(
            finalize_remote(
                self.opts.port,
                self.task_id,
                FinalizeRemoteInput {
                    blockers: &blockers,
                    approval_card,
                    ..FinalizeRemoteInput::new(TaskStatus::NeedsHuman, reason)
                }
            ),
            self.capture_reply(reply_preview),
        );
        build_human_report(&self.report_context(envelope), reason, reply)
    }

    fn observe_chat_url(
        &mut self,
        candidate: &str,
        session: &mut DelegateSession,
        last_saved_url: &mut String,
    ) {
        if !candidate.is_empty()
            && (is_specific_gemini_chat_url(candidate)
                || !is_specific_gemini_chat_url(&self.current_url))
        {
            self.current_url = candidate.to_owned();
        }
        maybe_update_session_chat_url(
            self.opts.persist_session,
            self.workspace_root,
            session,
            last_saved_url,
            candidate,
        );
    }

    async fn refresh_chat_url(
        &mut self,
        session: &mut DelegateSession,
        last_saved_url: &mut String,
    ) {
        refresh_final_chat_url(
            self.opts.persist_session,
            &self.cdp,
            &mut self.current_url,
            self.workspace_root,
            session,
            last_saved_url,
        )
        .await;
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct PreparedDelegate {
    pub(super) opts: DelegateOptions,
    pub(super) submitted: SubmitResponse,
    workspace_root: Option<PathBuf>,
    validated_attachments: Vec<PathBuf>,
    selectors: DomSelectors,
    targets: Vec<CdpTarget>,
    redaction_policy: Option<WorkspaceInfoResponse>,
}

impl PreparedDelegate {
    pub(super) fn session_url(&self) -> String {
        if self.opts.continue_chat {
            self.workspace_root
                .as_deref()
                .and_then(load_session)
                .map(|session| session.chat_url)
                .unwrap_or_else(|| super::GEMINI_APP_URL.into())
        } else {
            super::GEMINI_APP_URL.into()
        }
    }
}

const TRANSIENT_WEB_REFUSAL_MARKERS: &[&str] = &[
    "having a hard time fulfilling your request",
    "can i help you with something else instead",
    "something went wrong",
    "unable to complete your request",
    "encountered an error while processing",
    "tool access unavailable",
];

const DEFAULT_UNCLAIMED_TAB_SEC: u64 = 45;
const UNRESPONSIVE_TAB_MARKER: &str = "Gemini Web tab did not claim the task";

fn parse_unclaimed_tab_sec(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_UNCLAIMED_TAB_SEC)
}

fn is_unresponsive_tab_timeout(report: &DelegateReport) -> bool {
    report.status == TaskStatus::TimedOut
        && report.mcp_tool_calls == 0
        && report.changed_files.is_empty()
        && report
            .action_required
            .as_deref()
            .is_some_and(|msg| msg.contains(UNRESPONSIVE_TAB_MARKER))
}

fn is_transient_web_refusal(report: &DelegateReport) -> bool {
    if !report.changed_files.is_empty() {
        return false;
    }
    if !matches!(
        report.status,
        TaskStatus::CompletedUnreported | TaskStatus::Failed
    ) {
        return false;
    }
    let summary_lower = report.summary.to_ascii_lowercase();
    let excerpt_lower = report
        .web_reply_excerpt
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    TRANSIENT_WEB_REFUSAL_MARKERS
        .iter()
        .any(|marker| summary_lower.contains(marker) || excerpt_lower.contains(marker))
}

fn next_failover_candidates(
    candidates: &[String],
    failed_model: Option<&str>,
) -> Option<Vec<String>> {
    if candidates.len() < 2 {
        return None;
    }
    let remaining: Vec<String> = if let Some(failed) = failed_model.filter(|m| !m.trim().is_empty())
    {
        let filtered: Vec<String> = candidates
            .iter()
            .filter(|c| !web_model_matches(Some(failed), c))
            .cloned()
            .collect();
        if filtered.len() < candidates.len() {
            filtered
        } else {
            candidates[1..].to_vec()
        }
    } else {
        candidates[1..].to_vec()
    };
    if remaining.is_empty() {
        None
    } else {
        Some(remaining)
    }
}

async fn resolve_cache_workspace(opts: &DelegateOptions) -> Option<PathBuf> {
    if let Some(ws) = &opts.workspace {
        return fs::canonicalize(ws).ok().map(strip_verbatim_prefix);
    }
    get_json::<HealthResponse>(opts.port, "/health", Duration::from_secs(2))
        .await
        .ok()
        .and_then(|h| h.root)
        .map(PathBuf::from)
        .and_then(|p| fs::canonicalize(&p).ok().map(strip_verbatim_prefix))
}

pub(super) async fn execute_delegate_internal(
    mut opts: DelegateOptions,
) -> Result<DelegateReport, DelegateError> {
    let cache_lookup = if super::cache::is_cacheable(&opts) {
        resolve_cache_workspace(&opts).await.map(|ws| {
            let key = super::cache::compute_cache_key(&ws, &opts);
            (ws, key)
        })
    } else {
        None
    };
    if let Some((ref ws, ref key)) = cache_lookup
        && let Some(cached) = super::cache::load_cached_report(ws, key, opts.cache_ttl_sec)
    {
        eprintln!(
            "[GemLatch] Cache hit for read-only task (key={}, ttl={}s); skipping Gemini Web.",
            &key[..12],
            opts.cache_ttl_sec
        );
        return Ok(cached);
    }

    let mut unresponsive_retries = 0u32;
    loop {
        let prepared = Box::pin(prepare_delegate(opts.clone())).await?;
        let report_ws = prepared.workspace_root.clone();
        let report = Box::pin(execute_prepared(prepared)).await?;
        if is_unresponsive_tab_timeout(&report) && unresponsive_retries < 1 {
            unresponsive_retries += 1;
            eprintln!(
                "[GemLatch] Unresponsive Gemini Web tab detected (0 MCP calls); reopening a fresh /app tab and retrying once..."
            );
            opts.continue_chat = false;
            continue;
        }
        let failover_reason =
            if report.status == TaskStatus::RateLimited && report.changed_files.is_empty() {
                Some("rate_limited")
            } else if is_transient_web_refusal(&report) {
                Some("transient_web_refusal")
            } else {
                None
            };
        if let Some(reason) = failover_reason
            && let Some(next_models) =
                next_failover_candidates(&opts.web_model_candidates, report.web_model.as_deref())
        {
            eprintln!(
                "[GemLatch] Model {:?} failed ({reason}); failing over to {:?} in a fresh chat...",
                report.web_model, next_models
            );
            opts.web_model_candidates = next_models;
            opts.continue_chat = false;
            continue;
        }
        if let Some((ref ws, ref key)) = cache_lookup {
            let target_ws = report_ws.as_deref().unwrap_or(ws.as_path());
            super::cache::store_cached_report(target_ws, key, &report);
        }
        return Ok(report);
    }
}

pub(super) async fn prepare_delegate(
    opts: DelegateOptions,
) -> Result<PreparedDelegate, DelegateError> {
    prepare_delegate_with_poll_interval(opts, BUSY_POLL_INTERVAL).await
}

pub(super) async fn prepare_delegate_with_poll_interval(
    mut opts: DelegateOptions,
    poll_interval: Duration,
) -> Result<PreparedDelegate, DelegateError> {
    let selectors = DomSelectors::load_optional(opts.selectors_path.as_deref())
        .map_err(|err| DelegateError::new(DelegateErrorKind::LocalError, err.to_string()))?;

    let canonical_target = if let Some(target_ws) = &opts.workspace {
        match fs::canonicalize(target_ws) {
            Ok(p) if p.is_dir() => Some(strip_verbatim_prefix(p)),
            Ok(p) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("--workspace is not a directory: {}", p.display()),
                ));
            }
            Err(err) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("invalid --workspace {}: {err}", target_ws.display()),
                ));
            }
        }
    } else {
        None
    };

    let can_queue = !opts.force && opts.lease_owner.is_none() && opts.wait_if_busy_sec > 0;
    let queue_deadline = Instant::now() + Duration::from_secs(opts.wait_if_busy_sec);
    let raw_constraints = opts.constraints.clone();
    let raw_acceptance_criteria = opts.acceptance_criteria.clone();
    let raw_review_feedback = opts.review_feedback.clone();
    let raw_web_model_candidates = opts.web_model_candidates.clone();

    loop {
        let preflight_lock =
            super::cache::PreflightLock::acquire(opts.port, Duration::from_secs(5)).await;
        let health =
            match get_json::<HealthResponse>(opts.port, "/health", Duration::from_secs(3)).await {
                Ok(h) if h.status == "ok" => h,
                Ok(_) => {
                    return Err(DelegateError::new(
                        DelegateErrorKind::GatewayUnreachable,
                        format!("gateway on port {} is not healthy", opts.port),
                    ));
                }
                Err(err) => {
                    return Err(DelegateError::new(
                        DelegateErrorKind::GatewayUnreachable,
                        format!("cannot reach gateway on 127.0.0.1:{}: {err}", opts.port),
                    ));
                }
            };
        if !health.delegate.unwrap_or(false) {
            return Err(DelegateError::new(
                DelegateErrorKind::GatewayUnreachable,
                format!(
                    "gateway on port {} has delegate disabled; restart with --enable-delegate",
                    opts.port
                ),
            ));
        }
        let mut workspace_root = health.root.map(PathBuf::from);
        if let Some(canonical_target) = &canonical_target {
            let current_norm = workspace_root
                .as_deref()
                .and_then(|p| fs::canonicalize(p).ok())
                .map(strip_verbatim_prefix);
            let same = current_norm.as_ref().is_some_and(|cur| {
                if cfg!(windows) {
                    cur.to_string_lossy()
                        .eq_ignore_ascii_case(&canonical_target.to_string_lossy())
                } else {
                    cur == canonical_target
                }
            });
            if !same {
                match post_json::<Value>(
                    opts.port,
                    "/local/workspace",
                    &json!({ "root": canonical_target.display().to_string() }),
                    Duration::from_secs(5),
                )
                .await
                {
                    Ok(resp) => {
                        let new_root = resp
                            .get("root")
                            .and_then(Value::as_str)
                            .map(PathBuf::from)
                            .unwrap_or_else(|| canonical_target.clone());
                        workspace_root = Some(new_root);
                    }
                    Err(err) => {
                        let classified = classify_http_error(
                            &err,
                            &format!(
                                "failed to switch workspace to {}",
                                canonical_target.display()
                            ),
                        );
                        if can_queue && is_http_conflict(&err) {
                            drop(preflight_lock);
                            wait_for_gateway_idle(
                                opts.port,
                                queue_deadline,
                                poll_interval,
                                classified,
                            )
                            .await?;
                            continue;
                        }
                        return Err(classified);
                    }
                }
            }
        }

        let workspace_info = get_json::<WorkspaceInfoResponse>(
            opts.port,
            "/local/workspace",
            Duration::from_secs(3),
        )
        .await;
        let redactor = match &workspace_info {
            Ok(info) => info.redactor()?,
            Err(_) if health.redaction.is_none() => Redactor::default(),
            Err(err) => {
                return Err(classify_http_error(
                    err,
                    "failed to fetch gateway redaction policy",
                ));
            }
        };
        let mut attempt_constraints = raw_constraints.clone();
        let mut attempt_acceptance_criteria = raw_acceptance_criteria.clone();
        let mut attempt_review_feedback = raw_review_feedback.clone();
        redactor.redact_list(TextKind::Source, &mut attempt_constraints);
        redactor.redact_list(TextKind::Source, &mut attempt_acceptance_criteria);
        if let Some(feedback) = &mut attempt_review_feedback {
            *feedback = redactor.redact(TextKind::Source, feedback);
        }
        let validated_attachments = if opts.attachments.is_empty() {
            Vec::new()
        } else {
            let ws_info = workspace_info
                .as_ref()
                .map_err(|err| classify_http_error(err, "failed to fetch workspace policy"))?;
            let policy = AttachmentPolicy {
                workspace_root: PathBuf::from(&ws_info.root),
                read_roots: ws_info
                    .read_roots
                    .iter()
                    .map(|rr| ReadRootSpec {
                        alias: Some(rr.alias.clone()),
                        path: PathBuf::from(&rr.root),
                    })
                    .collect(),
                protected_paths: ws_info.protected_paths.iter().map(PathBuf::from).collect(),
                unrestricted_fs: ws_info.unrestricted_fs,
                attach_any: opts.attach_any,
            };
            resolve_attachments(&opts.attachments, &policy, &redactor)?
        };

        opts.web_model_candidates = raw_web_model_candidates.clone();
        super::worker::filter_models(&mut opts, health.redaction.is_some()).await?;
        let targets = list_targets(opts.cdp_port, Duration::from_secs(3))
            .await
            .map_err(|err| {
                DelegateError::new(
                    DelegateErrorKind::CdpUnavailable,
                    format!(
                        "Chrome CDP on 127.0.0.1:{} unavailable ({err}). Launch Chrome with --remote-debugging-port={}",
                        opts.cdp_port, opts.cdp_port
                    ),
                )
            })?;

        let mode = if opts.continue_chat {
            "continue"
        } else {
            "new"
        };
        let submitted = match post_json::<SubmitResponse>(
            opts.port,
            "/local/tasks",
            &json!({
                "prompt": opts.prompt,
                "mode": mode,
                "constraints": attempt_constraints,
                "acceptance_criteria": attempt_acceptance_criteria,
                "acceptance_commands": opts.acceptance_commands,
                "acceptance_cwd": opts.acceptance_cwd,
                "acceptance_timeout_sec": opts.acceptance_timeout_sec,
                "max_acceptance_retries": opts.max_acceptance_retries,
                "template": opts.template,
                "context_files": opts.context_files,
                "review_feedback": attempt_review_feedback,
                "batch_id": opts.batch_id,
                "batch_index": opts.batch_index,
                "allowed_write_globs": opts.allowed_write_globs,
                "forbidden_paths": opts.forbidden_paths,
                "managed": opts.managed,
                "lease_owner": opts.lease_owner,
                "workspace_root": workspace_root,
                "force": opts.force,
            }),
            Duration::from_secs(if opts.managed.is_some() { 70 } else { 5 }),
        )
        .await
        {
            Ok(submitted) => submitted,
            Err(err) => {
                let classified = classify_http_error(&err, "failed to submit task");
                if can_queue && is_http_conflict(&err) {
                    drop(preflight_lock);
                    wait_for_gateway_idle(opts.port, queue_deadline, poll_interval, classified)
                        .await?;
                    continue;
                }
                return Err(classified);
            }
        };

        opts.constraints = attempt_constraints;
        opts.acceptance_criteria = attempt_acceptance_criteria;
        opts.review_feedback = attempt_review_feedback;
        if let Some(root) = &submitted.root {
            workspace_root = Some(root.clone());
        }
        if opts.managed.is_some() {
            opts.workspace = None;
            opts.persist_session &= submitted.isolation_branch.is_none();
        }
        let redaction_policy = workspace_info.ok();
        return Ok(PreparedDelegate {
            opts,
            submitted,
            workspace_root,
            validated_attachments,
            selectors,
            targets,
            redaction_policy,
        });
    }
}

pub(super) async fn execute_prepared(
    prepared: PreparedDelegate,
) -> Result<DelegateReport, DelegateError> {
    let started = Instant::now();
    let PreparedDelegate {
        mut opts,
        submitted,
        workspace_root,
        validated_attachments,
        selectors,
        targets,
        redaction_policy,
    } = prepared;
    let redactor = redaction_policy
        .as_ref()
        .map(WorkspaceInfoResponse::redactor)
        .transpose()?
        .unwrap_or_default();
    opts.prompt = redactor.redact(TextKind::Source, &opts.prompt);
    if let Some(path) = &submitted.report_path {
        opts.report_path = Some(path.clone());
    }
    let task_id = submitted.task_id;

    let session = if opts.continue_chat {
        workspace_root.as_deref().and_then(load_session)
    } else {
        None
    };
    let (target, skip_mention, opened_new_tab) = match select_or_open_tab(
        opts.cdp_port,
        &targets,
        session.as_ref(),
        opts.continue_chat,
        &selectors,
    )
    .await
    {
        Ok(triple) => triple,
        Err(err) => {
            let _ = cancel_remote(opts.port, &task_id, false).await;
            return Err(DelegateError::new(DelegateErrorKind::CdpUnavailable, err));
        }
    };
    let Some(ws_url) = target.web_socket_debugger_url.as_deref() else {
        if opened_new_tab {
            let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
        }
        let _ = cancel_remote(opts.port, &task_id, false).await;
        return Err(DelegateError::new(
            DelegateErrorKind::CdpUnavailable,
            "selected Chrome tab has no webSocketDebuggerUrl",
        ));
    };
    // Best-effort bring tab forward so Chrome does not throttle cold-start hydration.
    let _ = activate_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
    let cdp = match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
        Ok(c) => c,
        Err(err) => {
            if opened_new_tab {
                let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
            }
            let _ = cancel_remote(opts.port, &task_id, false).await;
            return Err(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!("CDP connect failed: {err}"),
            ));
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), cdp.bring_to_front()).await;

    let mut page = DelegatePage {
        opts: &opts,
        cdp,
        selectors: &selectors,
        task_id: &task_id,
        current_url: target.url.clone(),
        web_meta: WebSessionMeta::default(),
        workspace_root: workspace_root.as_deref(),
        validated_attachments: &validated_attachments,
        redactor: &redactor,
        started,
    };
    let baseline_replies =
        match Box::pin(page.prepare_and_send(session.as_ref(), skip_mention)).await {
            Ok(baseline_replies) => baseline_replies,
            Err(StartError::NeedsHuman {
                block,
                url,
                last_reply_preview,
            }) => {
                if !url.is_empty() {
                    page.current_url = url;
                }
                let report = page.finish_human(None, block, &last_reply_preview).await;
                if matches!(block, HumanBlock::ApprovalCard)
                    && opts.persist_session
                    && is_specific_gemini_chat_url(&page.current_url)
                    && let Some(root) = page.workspace_root
                {
                    let _ = save_session(root, &page.session(target.id));
                }
                return Ok(report);
            }
            Err(StartError::Delegate(err)) => {
                if opened_new_tab {
                    let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
                }
                let _ = cancel_remote(opts.port, &task_id, false).await;
                return Err(err);
            }
        };
    let mut session_state = page.session(target.id);
    let mut last_saved_url = if is_specific_gemini_chat_url(&session_state.chat_url) {
        session_state.chat_url.clone()
    } else {
        String::new()
    };
    if opts.persist_session
        && let Some(root) = workspace_root.as_deref()
    {
        let _ = save_session(root, &session_state);
    }

    let mut report = Box::pin(watchdog_loop(
        page,
        baseline_replies,
        submitted.seq,
        &mut session_state,
        &mut last_saved_url,
    ))
    .await?;

    if opts.cross_review && report.status == TaskStatus::Completed {
        let review = run_cross_review(&opts, &report, workspace_root.as_deref()).await;
        let rejected = opts.fail_on_review_blocker
            && (review.blocker_count > 0 || review.verdict.as_deref() == Some("CHANGES_REQUESTED"));
        if review.status == exit_reason_for_code(EXIT_NEEDS_HUMAN) {
            report.exit_code = EXIT_NEEDS_HUMAN;
            report.exit_reason = review.status.clone();
            report.action_required = review.summary.clone();
        } else if rejected {
            report.exit_code = EXIT_REVIEW_REJECTED;
            report.exit_reason = "review_rejected".to_owned();
        }
        report.review = Some(review);
        update_persisted_full_report(&mut report);
    }

    Ok(report)
}

impl DelegatePage<'_> {
    async fn prepare_and_send(
        &mut self,
        session: Option<&DelegateSession>,
        skip_mention: bool,
    ) -> Result<usize, StartError> {
        let Self {
            opts,
            cdp,
            selectors,
            task_id,
            current_url,
            web_meta,
            validated_attachments,
            ..
        } = self;
        let ready_timeout = resolve_ready_timeout();
        let ready_deadline = Instant::now() + ready_timeout;
        let has_gates = opts.ui_mode.is_some() || !opts.web_model_candidates.is_empty();
        let mut interactive_ready_streak: u8 = 0;
        let mut complete_without_gates_since: Option<Instant> = None;
        let mut baseline_replies = loop {
            let probe = observe_page(cdp, selectors)
                .await
                .map_err(StartError::from_dom)?
                .value;
            if let Some(block) = HumanBlock::from_probe(&probe) {
                web_meta.web_model = probe.web_model;
                return Err(StartError::NeedsHuman {
                    block,
                    url: probe.url,
                    last_reply_preview: probe.last_reply_preview,
                });
            }
            if !probe.url.is_empty() {
                current_url.clone_from(&probe.url);
            }
            let fresh_chat_ok =
                opts.continue_chat || (probe.reply_count == 0 && !probe.url.starts_with("about:"));
            let gates_mounted =
                (opts.continue_chat || opts.ui_mode.is_none() || probe.ui_mode.is_some())
                    && (opts.web_model_candidates.is_empty() || probe.web_model.is_some());
            let page_complete = probe.ready_state.is_empty() || probe.ready_state == "complete";
            let page_interactive = probe.ready_state == "interactive";

            if probe.input_ready && fresh_chat_ok {
                if page_complete {
                    if gates_mounted {
                        web_meta.ui_mode = probe.ui_mode;
                        web_meta.web_model = probe.web_model;
                        break probe.reply_count;
                    }
                    let first_seen = *complete_without_gates_since.get_or_insert_with(Instant::now);
                    if first_seen.elapsed() >= Duration::from_secs(5) {
                        web_meta.ui_mode = probe.ui_mode;
                        web_meta.web_model = probe.web_model;
                        break probe.reply_count;
                    }
                } else if page_interactive {
                    // Heavy promo assets on Gemini landing pages can keep readyState="interactive"
                    // long after Angular/Quill controls are mounted. Require two consecutive
                    // responsive probes even when gates are mounted so initial hydration settles
                    // before dispatching CDP mouse clicks.
                    interactive_ready_streak = interactive_ready_streak.saturating_add(1);
                    let interactive_ok =
                        interactive_ready_streak >= 2 && (!has_gates || gates_mounted);
                    if interactive_ok {
                        web_meta.ui_mode = probe.ui_mode;
                        web_meta.web_model = probe.web_model;
                        break probe.reply_count;
                    }
                }
            } else {
                interactive_ready_streak = 0;
            }
            if Instant::now() >= ready_deadline {
                return Err(StartError::Delegate(DelegateError::new(
                    DelegateErrorKind::CdpUnavailable,
                    format!(
                        "Gemini Web input box did not become ready within {}s (ready_state={:?}, input_ready={}, ui_mode={:?}, web_model={:?}, url={:?})",
                        ready_timeout.as_secs(),
                        probe.ready_state,
                        probe.input_ready,
                        probe.ui_mode,
                        probe.web_model,
                        probe.url
                    ),
                )));
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        };
        // Hard fail-closed gate for UI mode (e.g. "task") and Web model candidates.
        if let Some(req_mode) = opts.ui_mode.as_deref() {
            if opts.continue_chat && web_meta.ui_mode.is_none() {
                let saved_mode = session.and_then(|s| s.ui_mode.as_deref());
                if ui_mode_matches(saved_mode, req_mode) {
                    web_meta.ui_mode = saved_mode.map(str::to_owned);
                } else {
                    return Err(StartError::Delegate(DelegateError::new(
                        DelegateErrorKind::GateMismatch,
                        format!(
                            "cannot verify required --ui-mode '{req_mode}' on --continue tab (saved session ui_mode: {saved_mode:?}); start a fresh tab with --new-chat"
                        ),
                    )));
                }
            } else {
                web_meta.ui_mode = Some(
                    ensure_ui_mode(cdp, selectors, req_mode)
                        .await
                        .map_err(StartError::from_dom)?,
                );
            }
        }

        if !opts.web_model_candidates.is_empty() {
            web_meta.web_model = Some(
                ensure_web_model_candidates(cdp, selectors, &opts.web_model_candidates)
                    .await
                    .map_err(StartError::from_dom)?,
            );
        }

        if opts.ui_mode.is_some() || !opts.web_model_candidates.is_empty() {
            let verify = probe_unblocked_page(cdp, selectors)
                .await
                .map_err(StartError::from_dom)?;
            if let Some(req_mode) = opts.ui_mode.as_deref()
                && (!opts.continue_chat || verify.ui_mode.is_some())
                && !ui_mode_matches(verify.ui_mode.as_deref(), req_mode)
            {
                return Err(StartError::Delegate(DelegateError::new(
                    DelegateErrorKind::GateMismatch,
                    format!(
                        "pre-send verification failed for --ui-mode '{req_mode}' (observed: {:?})",
                        verify.ui_mode
                    ),
                )));
            }
            if !opts.web_model_candidates.is_empty()
                && !opts
                    .web_model_candidates
                    .iter()
                    .any(|c| web_model_matches(verify.web_model.as_deref(), c))
            {
                return Err(StartError::Delegate(DelegateError::new(
                    DelegateErrorKind::GateMismatch,
                    format!(
                        "pre-send verification failed for --web-model {:?} (observed: {:?})",
                        opts.web_model_candidates, verify.web_model
                    ),
                )));
            }
            if verify.ui_mode.is_some() {
                web_meta.ui_mode = verify.ui_mode;
            }
            if verify.web_model.is_some() {
                web_meta.web_model = verify.web_model;
            }
            baseline_replies = verify.reply_count;
        }

        if let Some(model) = web_meta.web_model.as_deref() {
            super::worker::ensure_observed_model_ready(opts.port, model)
                .await
                .map_err(StartError::Delegate)?;
        }

        if !validated_attachments.is_empty() {
            attach_files(cdp, selectors, validated_attachments)
                .await
                .map_err(StartError::from_dom)?;
        }

        let mention_to_use = if skip_mention {
            None
        } else {
            opts.mention.as_deref()
        };
        let mut trigger = if opts.template.is_some_and(TaskTemplate::is_read_only) {
            format!(
                "Please call gemlatch tool `get_pending_task` with task_id=\"{task_id}\" to read the full specification. Use only read-only tools and wrap the result in your final assistant message with the nonce delimiters from the task instructions."
            )
        } else if opts.allow_text_sentinel {
            format!(
                "Please call gemlatch tool `get_pending_task` with task_id=\"{task_id}\" to read the full specification, complete the task using gemlatch tools (batch edits into minimal safe_patch calls with verification), and call `report_task_done` with task_id=\"{task_id}\" when finished. If report_task_done is unavailable, end your final message with a single line: GEMLATCH_DONE: {{\"task_id\":\"{task_id}\",\"status\":\"completed\",\"summary\":\"...\"}}"
            )
        } else {
            format!(
                "Please call gemlatch tool `get_pending_task` with task_id=\"{task_id}\" to read the full specification, complete the task using gemlatch tools (batch edits into minimal safe_patch calls with verification), and call `report_task_done` with task_id=\"{task_id}\" when finished."
            )
        };
        if !validated_attachments.is_empty() {
            trigger.push_str(&format!(
                " Note: {} file(s) are attached directly to this message; inspect them alongside the task instructions.",
                validated_attachments.len()
            ));
        }
        let trigger = self.redactor.redact(TextKind::Source, &trigger);
        send_prompt(cdp, selectors, mention_to_use, &trigger)
            .await
            .map_err(|err| match err {
                DomError::ApprovalRequired { .. } => StartError::from_dom(err),
                _ => StartError::Delegate(DelegateError::new(
                    DelegateErrorKind::CdpUnavailable,
                    format!("failed to send trigger prompt: {err}"),
                )),
            })?;
        Ok(baseline_replies)
    }
}

#[cfg(any(test, windows, target_os = "macos", target_os = "linux"))]
fn desktop_notify_disabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

fn notify_approval_required() {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        use std::process::{Command, Stdio};

        if cfg!(test)
            || desktop_notify_disabled(std::env::var("GEMLATCH_NO_NOTIFY").ok().as_deref())
        {
            return;
        }

        #[cfg(windows)]
        let mut command = {
            use std::os::windows::process::CommandExt;

            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let script = r"
try {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -AssemblyName System.Drawing
    $icon = New-Object System.Windows.Forms.NotifyIcon
    try {
        $icon.Icon = [System.Drawing.SystemIcons]::Information
        $icon.BalloonTipTitle = 'GemLatch - Approval Required'
        $icon.BalloonTipText = 'Gemini Web is waiting for your Allow / Deny decision in Chrome.'
        $icon.BalloonTipIcon = [System.Windows.Forms.ToolTipIcon]::Info
        $icon.Visible = $true
        $icon.ShowBalloonTip(8000)
        Start-Sleep -Seconds 9
    } finally {
        $icon.Dispose()
    }
} catch {}
";
            let mut command = Command::new("powershell.exe");
            command.creation_flags(CREATE_NO_WINDOW).args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                script,
            ]);
            command
        };

        #[cfg(target_os = "macos")]
        let mut command = {
            let mut command = Command::new("osascript");
            command.args([
                "-e",
                r#"display notification "Gemini Web is waiting for your Allow / Deny decision in Chrome." with title "GemLatch - Approval Required""#,
            ]);
            command
        };

        #[cfg(target_os = "linux")]
        let mut command = {
            let mut command = Command::new("notify-send");
            command.args([
                "GemLatch - Approval Required",
                "Gemini Web is waiting for your Allow / Deny decision in Chrome.",
            ]);
            command
        };

        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Dropping the child keeps the notification running and lets Tokio reap it.
        let _ = tokio::process::Command::from(command).spawn();
    }
}

#[derive(Default)]
struct ReplyStability {
    previous: Option<(usize, usize, u32, String)>,
    idle_samples: u8,
    last_idle_sample_at: Option<Instant>,
}

impl ReplyStability {
    fn observe(&mut self, probe: &PageProbe, has_new_reply: bool, busy: bool) -> bool {
        let same = self
            .previous
            .as_ref()
            .is_some_and(|(count, len, fingerprint, preview)| {
                *count == probe.reply_count
                    && *len == probe.last_reply_len
                    && *fingerprint == probe.last_reply_fingerprint
                    && *preview == probe.last_reply_preview
            });
        self.previous = Some((
            probe.reply_count,
            probe.last_reply_len,
            probe.last_reply_fingerprint,
            probe.last_reply_preview.clone(),
        ));
        if busy || probe.generating || !has_new_reply || !same {
            self.reset_idle();
            return false;
        }
        if self
            .last_idle_sample_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            self.idle_samples = self.idle_samples.saturating_add(1);
            self.last_idle_sample_at = Some(Instant::now());
        }
        self.idle_samples >= 3
    }

    fn reset_idle(&mut self) {
        self.idle_samples = 0;
        self.last_idle_sample_at = None;
    }

    fn last_preview(&self) -> &str {
        self.previous.as_ref().map_or("", |(_, _, _, text)| text)
    }
}

fn available_reply<'a>(preview: &'a str, saved_reply: Option<&'a str>) -> &'a str {
    if !preview.is_empty() {
        preview
    } else {
        saved_reply.unwrap_or("")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApprovalWaitAction {
    Started,
    Waiting,
    TimedOut,
}

#[derive(Default)]
struct ApprovalWaitState {
    started_at: Option<Instant>,
}

impl ApprovalWaitState {
    fn on_visible(&mut self, now: Instant, enabled: bool, timeout_sec: u64) -> ApprovalWaitAction {
        if !enabled || timeout_sec == 0 {
            return ApprovalWaitAction::TimedOut;
        }
        match self.started_at {
            None => {
                self.started_at = Some(now);
                ApprovalWaitAction::Started
            }
            Some(since)
                if now.saturating_duration_since(since) < Duration::from_secs(timeout_sec) =>
            {
                ApprovalWaitAction::Waiting
            }
            Some(_) => ApprovalWaitAction::TimedOut,
        }
    }

    fn on_cleared(&mut self) -> bool {
        self.started_at.take().is_some()
    }
}

async fn wait_for_termination_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => "Ctrl+C",
                _ = sigterm.recv() => "SIGTERM",
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
            "Ctrl+C"
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl+C"
    }
}

async fn watchdog_loop(
    mut page: DelegatePage<'_>,
    mut baseline_replies: usize,
    mut last_seq: u64,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
) -> Result<DelegateReport, DelegateError> {
    let deadline = Instant::now() + Duration::from_secs(page.opts.timeout_sec.max(5));
    let read_only = page.opts.template.is_some_and(TaskTemplate::is_read_only);
    let mut stability = ReplyStability::default();
    let mut saved_partial_reply: Option<String> = None;
    let mut nudge_deadline: Option<Instant> = None;
    let mut last_envelope: Option<TaskEnvelope> = None;
    let mut approval_wait = ApprovalWaitState::default();
    let unclaimed_tab_sec =
        parse_unclaimed_tab_sec(std::env::var("GEMLATCH_UNCLAIMED_TAB_SEC").ok().as_deref());
    let mut unclaimed_started = Instant::now();

    loop {
        let iter_started = Instant::now();
        if iter_started >= deadline {
            page.refresh_chat_url(session, last_saved_url).await;
            let reason = "Delegation exceeded --timeout-sec";
            let blockers = [reason.to_owned()];
            let fallback =
                available_reply(stability.last_preview(), saved_partial_reply.as_deref());
            let (_, reply) = tokio::join!(
                finalize_remote(
                    page.opts.port,
                    page.task_id,
                    FinalizeRemoteInput {
                        blockers: &blockers,
                        abort_inflight: true,
                        ..FinalizeRemoteInput::new(TaskStatus::TimedOut, reason)
                    }
                ),
                page.capture_reply(fallback),
            );
            return Ok(build_final_report(
                &page.report_context(last_envelope.as_ref()),
                TaskStatus::TimedOut,
                Some(reply),
                Some(reason.into()),
            ));
        }

        let wait_path = format!(
            "/local/tasks/{}/wait?timeout_ms=2000&after_seq={last_seq}",
            page.task_id
        );
        let wait_fut = async { Ok(observe_task(page.opts.port, &wait_path).await) };
        // Break out even when the gateway long poll has yet to return.
        let probe_fut = async {
            match observe_page(&mut page.cdp, page.selectors).await {
                Ok(probe) if probe.value.approval_card_visible => Err(probe.value),
                result => Ok(result),
            }
        };
        let round = tokio::select! {
            sig = wait_for_termination_signal() => {
                let _ = cancel_remote(page.opts.port, page.task_id, true).await;
                return Ok(build_final_report(
                    &page.report_context(last_envelope.as_ref()),
                    TaskStatus::Cancelled,
                    None,
                    Some(format!("Cancelled by {sig}")),
                ));
            }
            result = async { tokio::try_join!(wait_fut, probe_fut) } => result,
        };
        let (wait_res, probe_res) = match round {
            Ok(pair) => pair,
            Err(probe) => {
                page.observe_chat_url(&probe.url, session, last_saved_url);
                match approval_wait.on_visible(
                    Instant::now(),
                    page.opts.wait_for_approval,
                    page.opts.approval_timeout_sec,
                ) {
                    ApprovalWaitAction::Started => {
                        eprintln!(
                            "\x07[GemLatch] Action required: Gemini Web is showing an Allow/Deny approval card. Waiting up to {}s for manual approval in Chrome...",
                            page.opts.approval_timeout_sec
                        );
                        notify_approval_required();
                        stability.reset_idle();
                        sleep_remainder(iter_started, Duration::from_millis(500)).await;
                        continue;
                    }
                    ApprovalWaitAction::Waiting => {
                        stability.reset_idle();
                        sleep_remainder(iter_started, Duration::from_millis(500)).await;
                        continue;
                    }
                    ApprovalWaitAction::TimedOut => {
                        let fallback = available_reply(
                            &probe.last_reply_preview,
                            saved_partial_reply.as_deref(),
                        );
                        return Ok(page
                            .finish_human(
                                last_envelope.as_ref(),
                                HumanBlock::ApprovalCard,
                                fallback,
                            )
                            .await);
                    }
                }
            }
        };

        if let Ok(probe) = &probe_res {
            page.observe_chat_url(&probe.value.url, session, last_saved_url);
            if !probe.value.approval_card_visible && approval_wait.on_cleared() {
                eprintln!("[GemLatch] Approval card cleared; resuming task monitoring...");
                stability.reset_idle();
                unclaimed_started = Instant::now();
            }
        }

        let task =
            wait_res.map_err(|err| classify_http_error(&err, "Gateway observation failed"))?;
        let env = task.value;
        last_seq = env.seq;
        if env.task.status.is_terminal() {
            page.refresh_chat_url(session, last_saved_url).await;
            let status = env.task.status;
            let reply = if has_partial_output(status) {
                let preview = probe_res
                    .as_ref()
                    .map_or(stability.last_preview(), |p| &p.value.last_reply_preview);
                Some(
                    page.capture_reply(available_reply(preview, saved_partial_reply.as_deref()))
                        .await,
                )
            } else {
                None
            };
            return Ok(build_final_report(
                &page.report_context(Some(&env)),
                status,
                reply,
                None,
            ));
        }
        last_envelope = Some(env);
        let probe = match probe_res {
            Ok(probe) => probe,
            Err(err) => return Err(page.cdp_monitor_error(err).await),
        };
        if task.recovered || probe.recovered {
            stability.reset_idle();
        }
        let probe = probe.value;
        let envelope = last_envelope.as_ref();
        let fallback = available_reply(&probe.last_reply_preview, saved_partial_reply.as_deref());
        if let Some(block) = HumanBlock::from_probe(&probe) {
            if probe.web_model.is_some() {
                page.web_meta.web_model = probe.web_model.clone();
            }
            return Ok(page.finish_human(envelope, block, fallback).await);
        }

        let heartbeat_active = envelope.is_some_and(|env| {
            env.mcp_heartbeat.in_flight_calls > 0
                || (!read_only && recent_activity(&env.mcp_heartbeat, Duration::from_secs(15)))
        });
        let has_new_reply =
            probe.reply_count > baseline_replies && (read_only || probe.last_reply_len > 0);
        let task_claimed = envelope.is_some_and(|env| {
            env.mcp_heartbeat.total_calls_for_task > 0 || env.task.status != TaskStatus::Pending
        });
        if task_claimed || probe.generating || probe.approval_card_visible || heartbeat_active {
            unclaimed_started = Instant::now();
        } else if unclaimed_tab_sec > 0
            && unclaimed_started.elapsed() >= Duration::from_secs(unclaimed_tab_sec)
        {
            let _ = cancel_remote(page.opts.port, page.task_id, true).await;
            let _ = close_tab(
                page.opts.cdp_port,
                &session.target_id,
                Duration::from_secs(2),
            )
            .await;
            return Ok(build_final_report(
                &page.report_context(envelope),
                TaskStatus::TimedOut,
                None,
                Some(format!(
                    "{UNRESPONSIVE_TAB_MARKER} within {unclaimed_tab_sec}s; closed frozen tab for retry"
                )),
            ));
        }

        if !stability.observe(&probe, has_new_reply, heartbeat_active) {
            sleep_remainder(iter_started, Duration::from_millis(500)).await;
            continue;
        }

        if read_only {
            let nonce = envelope.and_then(|env| env.task.nonce.as_deref());
            let Some(nonce) = nonce else {
                sleep_remainder(iter_started, Duration::from_millis(500)).await;
                continue;
            };
            let Observation {
                value: (latest, reply),
                recovered,
            } = match observe_reply(&mut page.cdp, page.selectors).await {
                Ok(observation) => observation,
                Err(err) => return Err(page.cdp_monitor_error(err).await),
            };
            if recovered {
                stability.reset_idle();
            }
            page.observe_chat_url(&latest.url, session, last_saved_url);
            if let Some(block) = HumanBlock::from_probe(&latest) {
                if matches!(block, HumanBlock::ApprovalCard) {
                    match approval_wait.on_visible(
                        Instant::now(),
                        page.opts.wait_for_approval,
                        page.opts.approval_timeout_sec,
                    ) {
                        ApprovalWaitAction::Started => {
                            eprintln!(
                                "\x07[GemLatch] Action required: Gemini Web is showing an Allow/Deny approval card. Waiting up to {}s for manual approval in Chrome...",
                                page.opts.approval_timeout_sec
                            );
                            notify_approval_required();
                            stability.reset_idle();
                            sleep_remainder(iter_started, Duration::from_millis(500)).await;
                            continue;
                        }
                        ApprovalWaitAction::Waiting => {
                            stability.reset_idle();
                            sleep_remainder(iter_started, Duration::from_millis(500)).await;
                            continue;
                        }
                        ApprovalWaitAction::TimedOut => {}
                    }
                }
                let fallback = available_reply(&reply, saved_partial_reply.as_deref());
                return Ok(page.finish_human(envelope, block, fallback).await);
            }
            if !stability.observe(&latest, latest.reply_count > baseline_replies, false) {
                sleep_remainder(iter_started, Duration::from_millis(500)).await;
                continue;
            }
            if let Some(result) = extract_nonce_result(&reply, nonce) {
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(finish_nonce_report(
                    &page,
                    envelope,
                    TaskStatus::Completed,
                    result,
                    None,
                )
                .await);
            }
            if let Some(sentinel) = matching_sentinel(&page, Some(&reply)) {
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(
                    finish_with_sentinel(&page, envelope, sentinel, Some(&reply), None).await,
                );
            }
            if saved_partial_reply.is_some() {
                let warning = "Gemini Web reply still lacks a valid nonce-delimited result after one follow-up.";
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(finish_nonce_report(
                    &page,
                    envelope,
                    TaskStatus::CompletedUnreported,
                    warning,
                    Some(reply),
                )
                .await);
            }

            let checkpoint = build_nonce_report(
                &page.report_context(envelope),
                TaskStatus::CompletedUnreported,
                "Gemini Web reply lacks a valid nonce-delimited result.",
                Some(reply.clone()),
            );
            if !checkpoint.saved_to_requested_path {
                finalize_nonce_report(&page, &checkpoint.report).await;
                return Ok(checkpoint.report);
            }
            let (open, close) = result_delimiters(nonce);
            let nudge = format!("Please resend the same result wrapped with {open} and {close}.");
            match send_follow_up(&page.cdp, page.selectors, &nudge).await {
                Ok(()) => {
                    saved_partial_reply = Some(reply);
                    baseline_replies = latest.reply_count;
                    stability.reset_idle();
                }
                Err(DomError::ApprovalRequired {
                    url,
                    last_reply_preview,
                }) => {
                    page.observe_chat_url(&url, session, last_saved_url);
                    let fallback = available_reply(&last_reply_preview, Some(reply.as_str()));
                    return Ok(page
                        .finish_human(envelope, HumanBlock::ApprovalCard, fallback)
                        .await);
                }
                Err(_) => {
                    let warning = "Gemini Web reply lacks a valid nonce-delimited result and the follow-up could not be confirmed.";
                    let latest_reply = page.capture_reply(&reply).await;
                    return Ok(finish_nonce_report(
                        &page,
                        envelope,
                        TaskStatus::CompletedUnreported,
                        warning,
                        Some(latest_reply),
                    )
                    .await);
                }
            }
            continue;
        }

        if page.opts.nudge_once && nudge_deadline.is_none() {
            stability.reset_idle();
            nudge_deadline = Some(Instant::now() + Duration::from_secs(30));
            let nudge = format!(
                "Please call report_task_done for task_id=\"{}\" now.",
                page.task_id
            );
            if let Err(DomError::ApprovalRequired {
                url,
                last_reply_preview,
            }) = send_prompt(&page.cdp, page.selectors, None, &nudge).await
            {
                page.observe_chat_url(&url, session, last_saved_url);
                return Ok(page
                    .finish_human(envelope, HumanBlock::ApprovalCard, &last_reply_preview)
                    .await);
            }
            continue;
        }

        if nudge_deadline.is_none_or(|d| Instant::now() >= d) {
            page.refresh_chat_url(session, last_saved_url).await;
            return Ok(finish_with_fallback(&page, envelope, fallback).await);
        }
        sleep_remainder(iter_started, Duration::from_millis(500)).await;
    }
}

fn build_nonce_report(
    ctx: &ReportContext<'_>,
    status: TaskStatus,
    summary: &str,
    partial_reply: Option<String>,
) -> ReportPersistence {
    let risk_points = if partial_reply.is_some() {
        vec![summary.to_owned()]
    } else {
        Vec::new()
    };
    assemble_and_persist_reports(
        ctx,
        status,
        ReportAssemblyInput {
            summary: summary.to_owned(),
            git_stat: ctx
                .workspace_root
                .map(compute_git_diff_stat)
                .unwrap_or_default(),
            risk_points,
            web_reply_excerpt: partial_reply,
            allow_compact_excerpt: true,
            ..Default::default()
        },
    )
}

async fn finish_nonce_report(
    page: &DelegatePage<'_>,
    envelope: Option<&TaskEnvelope>,
    status: TaskStatus,
    summary: &str,
    partial_reply: Option<String>,
) -> DelegateReport {
    let report = build_nonce_report(
        &page.report_context(envelope),
        status,
        summary,
        partial_reply,
    )
    .report;
    finalize_nonce_report(page, &report).await;
    report
}

async fn finalize_nonce_report(page: &DelegatePage<'_>, report: &DelegateReport) {
    let _ = finalize_remote(
        page.opts.port,
        page.task_id,
        FinalizeRemoteInput {
            blockers: &report.blockers,
            risk_points: &report.risk_points,
            ..FinalizeRemoteInput::new(report.status, &report.summary)
        },
    )
    .await;
}

async fn sleep_remainder(started: Instant, min_interval: Duration) {
    let elapsed = started.elapsed();
    if elapsed < min_interval {
        tokio::time::sleep(min_interval - elapsed).await;
    }
}

fn recent_activity(hb: &McpHeartbeat, window: Duration) -> bool {
    let Some(ts) = hb.last_activity_at.as_deref() else {
        return false;
    };
    let Ok(parsed) = DateTime::parse_from_rfc3339(ts) else {
        return false;
    };
    let elapsed = Utc::now().signed_duration_since(parsed.with_timezone(&Utc));
    elapsed.to_std().is_ok_and(|d| d < window)
}

fn matching_sentinel(page: &DelegatePage<'_>, reply: Option<&str>) -> Option<SentinelDone> {
    if !page.opts.allow_text_sentinel {
        return None;
    }
    let sentinel = reply.and_then(parse_sentinel)?;
    (sentinel.task_id.as_deref() == Some(page.task_id)).then_some(sentinel)
}

async fn finish_with_sentinel(
    page: &DelegatePage<'_>,
    envelope: Option<&TaskEnvelope>,
    sentinel: SentinelDone,
    reply: Option<&str>,
    git_stat: Option<&str>,
) -> DelegateReport {
    let has_acceptance = !page.opts.acceptance_commands.is_empty()
        || envelope.is_some_and(|e| !e.task.acceptance_commands.is_empty());
    let mut risk_points = sentinel.risk_points;
    let mut blockers = sentinel.blockers;
    let status = if has_acceptance && sentinel.status == ReportStatus::Completed {
        let reason = "跳过 report_task_done，服务端验收门未执行".to_owned();
        if !risk_points.iter().any(|r| r == &reason) {
            risk_points.push(reason.clone());
        }
        if !blockers.iter().any(|b| b == &reason) {
            blockers.push(reason);
        }
        TaskStatus::CompletedUnreported
    } else {
        sentinel.status.into()
    };
    let git_stat = git_stat.map(str::to_owned).unwrap_or_else(|| {
        page.workspace_root
            .map(compute_git_diff_stat)
            .unwrap_or_default()
    });
    let _ = finalize_remote(
        page.opts.port,
        page.task_id,
        FinalizeRemoteInput {
            changed_files: &sentinel.changed_files,
            verification: sentinel.verification.as_deref(),
            blockers: &blockers,
            questions: &sentinel.questions,
            ..FinalizeRemoteInput::new(status, &sentinel.summary)
        },
    )
    .await;
    assemble_and_persist_reports(
        &page.report_context(envelope),
        status,
        ReportAssemblyInput {
            summary: sentinel.summary,
            changed_files: sentinel.changed_files,
            verification: sentinel.verification,
            git_stat,
            risk_points,
            questions: sentinel.questions,
            blockers,
            web_reply_excerpt: reply.map(str::to_owned),
            action_required: None,
            allow_compact_excerpt: false,
        },
    )
    .report
}

async fn finish_with_fallback(
    page: &DelegatePage<'_>,
    envelope: Option<&TaskEnvelope>,
    reply_preview: &str,
) -> DelegateReport {
    let reply = read_last_reply(&page.cdp, page.selectors).await.ok();
    let git_stat = page
        .workspace_root
        .map(compute_git_diff_stat)
        .unwrap_or_default();
    if let Some(sentinel) = matching_sentinel(page, reply.as_deref()) {
        return finish_with_sentinel(page, envelope, sentinel, reply.as_deref(), Some(&git_stat))
            .await;
    }

    let looks_like_question = git_stat.trim().is_empty()
        && reply
            .as_deref()
            .is_some_and(|text| text.trim_end().ends_with(['?', '？']));
    let status = if looks_like_question {
        TaskStatus::NeedsInput
    } else {
        TaskStatus::CompletedUnreported
    };
    let fallback_summary = if looks_like_question {
        "Gemini Web asked a clarifying question; see web_reply_excerpt."
    } else {
        "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat."
    };
    let _ = finalize_remote(
        page.opts.port,
        page.task_id,
        FinalizeRemoteInput::new(status, fallback_summary),
    )
    .await;
    build_final_report(
        &page.report_context(envelope),
        status,
        Some(reply.unwrap_or_else(|| reply_preview.to_owned())),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        ApprovalWaitAction, ApprovalWaitState, DelegateReport, Duration, HumanBlock, Instant,
        PageProbe, ReplyStability, TaskStatus, desktop_notify_disabled, is_transient_web_refusal,
        next_failover_candidates,
    };

    #[test]
    fn transient_web_refusal_detects_unmodified_generic_refusals() {
        let refusal = DelegateReport {
            status: TaskStatus::CompletedUnreported,
            web_reply_excerpt: Some(
                "I'm having a hard time fulfilling your request. Can I help you with something else instead?"
                    .into(),
            ),
            ..Default::default()
        };
        assert!(is_transient_web_refusal(&refusal));

        let with_edits = DelegateReport {
            changed_files: vec!["src/lib.rs".into()],
            ..refusal.clone()
        };
        assert!(!is_transient_web_refusal(&with_edits));

        let completed = DelegateReport {
            status: TaskStatus::Completed,
            ..refusal
        };
        assert!(!is_transient_web_refusal(&completed));
    }

    #[test]
    fn next_failover_candidates_drops_failed_model_and_stops_when_exhausted() {
        let pair = vec!["Neon".into(), "Hydrogen".into()];
        assert_eq!(
            next_failover_candidates(&pair, Some("Gemini 4 Neon")),
            Some(vec!["Hydrogen".into()])
        );
        assert_eq!(
            next_failover_candidates(&pair, None),
            Some(vec!["Hydrogen".into()])
        );
        assert_eq!(
            next_failover_candidates(&["Hydrogen".into()], Some("Hydrogen")),
            None
        );
        assert_eq!(next_failover_candidates(&[], Some("Neon")), None);
    }

    #[test]
    fn approval_wait_state_waits_resumes_and_times_out() {
        let mut wait = ApprovalWaitState::default();
        let t0 = Instant::now();
        assert_eq!(
            wait.on_visible(t0, false, 180),
            ApprovalWaitAction::TimedOut
        );
        assert_eq!(wait.on_visible(t0, true, 0), ApprovalWaitAction::TimedOut);

        assert_eq!(wait.on_visible(t0, true, 10), ApprovalWaitAction::Started);
        assert_eq!(
            wait.on_visible(t0 + Duration::from_secs(5), true, 10),
            ApprovalWaitAction::Waiting
        );
        assert!(wait.on_cleared());
        assert!(!wait.on_cleared());

        // Second approval card starts a fresh timer and times out cleanly.
        let t1 = t0 + Duration::from_secs(6);
        assert_eq!(wait.on_visible(t1, true, 10), ApprovalWaitAction::Started);
        assert_eq!(
            wait.on_visible(t1 + Duration::from_secs(10), true, 10),
            ApprovalWaitAction::TimedOut
        );
    }

    #[test]
    fn approval_card_takes_precedence_over_other_page_states() {
        let probe = PageProbe {
            approval_card_visible: true,
            login_redirect: true,
            captcha_required: true,
            generating: true,
            ..Default::default()
        };
        assert!(matches!(
            HumanBlock::from_probe(&probe),
            Some(HumanBlock::ApprovalCard)
        ));
    }

    #[test]
    fn reply_stability_requires_three_idle_samples_and_resets_on_content_changes() {
        let mut stability = ReplyStability::default();
        let mut probe = PageProbe {
            generating: true,
            reply_count: 1,
            last_reply_len: 4,
            last_reply_preview: "abcd".into(),
            ..Default::default()
        };
        for _ in 0..3 {
            assert!(!stability.observe(&probe, true, false));
        }
        probe.generating = false;
        assert!(!stability.observe(&probe, true, false));
        stability.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
        assert!(!stability.observe(&probe, true, false));
        probe.last_reply_preview = "efgh".into();
        assert!(!stability.observe(&probe, true, false));
        for expected in [false, false, true] {
            stability.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
            assert_eq!(stability.observe(&probe, true, false), expected);
        }
    }

    #[test]
    fn reply_stability_resets_when_only_the_full_reply_fingerprint_changes() {
        let mut stability = ReplyStability::default();
        let mut probe = PageProbe {
            reply_count: 1,
            last_reply_len: 300,
            last_reply_fingerprint: 1,
            last_reply_preview: "x".repeat(240),
            ..Default::default()
        };
        assert!(!stability.observe(&probe, true, false));
        for expected in [false, false, true] {
            stability.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
            assert_eq!(stability.observe(&probe, true, false), expected);
        }
        probe.last_reply_fingerprint = 2;
        assert!(!stability.observe(&probe, true, false));
        assert_eq!(stability.idle_samples, 0);
    }

    #[test]
    fn desktop_notify_disabled_parses_env_values() {
        for value in ["1", "true", "TRUE", "TrUe"] {
            assert!(desktop_notify_disabled(Some(value)), "{value}");
        }
        assert!(!desktop_notify_disabled(Some("0")));
        assert!(!desktop_notify_disabled(None));
    }

    #[test]
    fn unhealthy_landing_title_and_unclaimed_timeout_helpers() {
        use super::{
            DEFAULT_UNCLAIMED_TAB_SEC, UNRESPONSIVE_TAB_MARKER, is_unresponsive_tab_timeout,
            parse_unclaimed_tab_sec,
        };
        assert!(super::super::session::is_unhealthy_landing_title(
            "Tool Access Unavailable - Google Gemini"
        ));
        assert!(super::super::session::is_unhealthy_landing_title(
            "Something went wrong - Google Gemini"
        ));
        assert!(!super::super::session::is_unhealthy_landing_title(
            "Google Gemini"
        ));

        assert_eq!(parse_unclaimed_tab_sec(None), DEFAULT_UNCLAIMED_TAB_SEC);
        assert_eq!(parse_unclaimed_tab_sec(Some("0")), 0);
        assert_eq!(parse_unclaimed_tab_sec(Some("60")), 60);
        assert_eq!(
            parse_unclaimed_tab_sec(Some("bad")),
            DEFAULT_UNCLAIMED_TAB_SEC
        );

        let report = DelegateReport {
            status: TaskStatus::TimedOut,
            mcp_tool_calls: 0,
            action_required: Some(format!(
                "{UNRESPONSIVE_TAB_MARKER} within 45s; closed frozen tab for retry"
            )),
            ..DelegateReport::default()
        };
        assert!(is_unresponsive_tab_timeout(&report));

        let mut claimed_report = report.clone();
        claimed_report.mcp_tool_calls = 2;
        assert!(!is_unresponsive_tab_timeout(&claimed_report));
    }
}
