use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::clock::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

use crate::cdp::{CdpClient, CdpTarget, activate_tab, close_tab, list_targets};
use crate::gemini_dom::{
    DomError, DomSelectors, PageProbe, SentinelDone, attach_files, click_stop_and_wait_idle,
    ensure_ui_mode, ensure_web_model_candidates, extract_nonce_result, parse_sentinel,
    prepare_prompt, probe_unblocked_page, read_last_reply, send_follow_up, send_prompt,
    submit_prepared_prompt, ui_mode_matches, web_model_matches,
};
use crate::local_http::{get_json, post_json};
use crate::redact::{Redactor, TextKind};
use crate::sandbox::{ReadRootSpec, strip_verbatim_prefix};
use crate::task_bus::{McpHeartbeat, ReportStatus, TaskStatus, TaskTemplate, result_delimiters};

use super::attach::{AttachmentPolicy, WorkspaceInfoResponse, resolve_attachments};
use super::cdp_lease::CdpUiDispatchGuard;

use super::monitor::{Observation, observe_page, observe_reply, observe_task};
use super::report::{
    DelegateReport, ReportAssemblyInput, ReportContext, ReportPersistence,
    assemble_and_persist_reports, build_final_report, build_human_report, has_partial_output,
    update_persisted_full_report,
};
use super::review::run_cross_review;
use super::session::{
    DelegateSession, FinalizeRemoteInput, HealthResponse, SubmitResponse, TaskEnvelope,
    WebSessionMeta, cancel_remote, classify_dom_error, classify_http_error, finalize_remote,
    gemini_tab_urls_match, is_gemini_host_url, is_specific_gemini_chat_url, load_session,
    load_session_for_task, maybe_update_session_chat_url, refresh_final_chat_url, save_session,
    save_session_for_task, select_or_open_leased_tab,
};
use super::{
    DelegateError, DelegateErrorKind, DelegateOptions, EXIT_FAILED, EXIT_NEEDS_HUMAN,
    EXIT_REVIEW_REJECTED, exit_reason_for_code,
};

pub(super) fn extract_approval_tool(reply: &str) -> Option<String> {
    if let Some(tool) = crate::gemini_dom::extract_approval_tool_name(reply) {
        return Some(tool);
    }
    let marker = "Let Gemini use ";
    let idx = reply.find(marker)?;
    let rest = &reply[idx + marker.len()..];
    let raw = rest.split(['?', '？', '\n', '\r']).next()?.trim();
    let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty()
        || cleaned.len() > 80
        || !cleaned
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.'))
    {
        return None;
    }
    Some(cleaned)
}

const DEFAULT_READY_TIMEOUT_SEC: u64 = 60;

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
            ref approval @ DomError::ApprovalRequired { .. } => {
                crate::error_log::record_dom_error("gemini_dom", approval);
                let DomError::ApprovalRequired {
                    url,
                    last_reply_preview,
                } = err
                else {
                    unreachable!()
                };
                Self::NeedsHuman {
                    block: HumanBlock::ApprovalCard,
                    url,
                    last_reply_preview,
                }
            }
            blocked @ DomError::DispatchBlocked(_) => {
                Self::Delegate(classify_dom_error(blocked).with_send_phase("not_sent"))
            }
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
        handle_dispatch_error(self.opts, self.task_id, true).await;
        classify_dom_error(err).with_send_phase("sent")
    }

    fn session(&self, target_id: String) -> DelegateSession {
        DelegateSession {
            target_id,
            chat_url: self.current_url.clone(),
            mentioned_app: self.opts.mention.clone(),
            ui_mode: self.web_meta.ui_mode.clone(),
            web_model: self.web_meta.web_model.clone(),
            updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            task_id: self.opts.allow_concurrent.then(|| self.task_id.to_owned()),
            batch_id: self.opts.batch_id.clone(),
        }
    }

    async fn finish_human(
        &self,
        envelope: Option<&TaskEnvelope>,
        block: HumanBlock,
        reply_preview: &str,
    ) -> DelegateReport {
        if let Some(pause) = &self.opts.dispatch_paused {
            pause.cancel();
        }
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
            let duration_ms = Some(self.started.elapsed().as_millis() as u64);
            let confirmation = finalize_remote(
                self.opts.port,
                self.task_id,
                FinalizeRemoteInput {
                    actual_model: self.web_meta.web_model.as_deref(),
                    error_code: Some("rate_limited"),
                    duration_ms,
                    ..FinalizeRemoteInput::new(TaskStatus::RateLimited, reason)
                },
            )
            .await;
            let mut report = build_final_report(
                &self.report_context(envelope),
                TaskStatus::RateLimited,
                Some(self.capture_reply(reply_preview).await),
                Some(reason.into()),
            )
            .await;
            report.retry_after_sec = Some(retry);
            update_persisted_full_report(&mut report);
            return confirmed_report(report, confirmation);
        }
        let approval_card = matches!(block, HumanBlock::ApprovalCard);
        if approval_card {
            eprintln!(
                "\x07[GemLatch] Action required: Gemini Web is showing an Allow/Deny approval card. Switch to the debug Chrome window to approve or deny."
            );
            notify_approval_required();
        }
        let reply = {
            let captured = self.capture_reply(reply_preview).await;
            if approval_card && captured.is_empty() {
                // The approval UI can mount just before the partial text appears.
                tokio::time::sleep(Duration::from_millis(200)).await;
                self.capture_reply(reply_preview).await
            } else {
                captured
            }
        };
        let approval_tool = approval_card
            .then(|| extract_approval_tool(&reply))
            .flatten();
        let reason_owned = match (&block, &approval_tool) {
            (HumanBlock::ApprovalCard, Some(tool)) => {
                format!(
                    "Gemini Web is showing an Allow/Deny approval card in Chrome (tool: {tool})."
                )
            }
            _ => block.reason().to_owned(),
        };
        let error_code = match block {
            HumanBlock::ApprovalCard => "approval_card",
            HumanBlock::Login => "login_required",
            HumanBlock::Captcha => "captcha_required",
            HumanBlock::RateLimited(_) => "rate_limited",
        };
        let duration_ms = Some(self.started.elapsed().as_millis() as u64);
        let blockers = [reason_owned.clone()];
        let confirmation = finalize_remote(
            self.opts.port,
            self.task_id,
            FinalizeRemoteInput {
                blockers: &blockers,
                approval_card,
                actual_model: self.web_meta.web_model.as_deref(),
                error_code: Some(error_code),
                duration_ms,
                approval_tool: approval_tool.as_deref(),
                ..FinalizeRemoteInput::new(TaskStatus::NeedsHuman, &reason_owned)
            },
        )
        .await;
        confirmed_report(
            build_human_report(&self.report_context(envelope), &reason_owned, reply).await,
            confirmation,
        )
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
            self.opts.allow_concurrent.then_some(self.task_id),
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
            self.opts.allow_concurrent.then_some(self.task_id),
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
        if let Some(tab_url) = self.opts.tab_url.as_deref() {
            return tab_url.to_owned();
        }
        if self.opts.continue_chat {
            if self.opts.allow_concurrent {
                self.workspace_root
                    .as_deref()
                    .and_then(|root| load_session_for_task(root, &self.submitted.task_id))
                    .map(|session| session.chat_url)
                    .unwrap_or_else(|| super::GEMINI_APP_URL.into())
            } else {
                self.workspace_root
                    .as_deref()
                    .and_then(load_session)
                    .map(|session| session.chat_url)
                    .unwrap_or_else(|| super::GEMINI_APP_URL.into())
            }
        } else {
            super::GEMINI_APP_URL.into()
        }
    }
}

// Managed tasks finalize through the worker. Cancelling them here would replace
// the failure reason in their durable report with a generic cancellation.
async fn handle_dispatch_error(opts: &DelegateOptions, task_id: &str, blocking: bool) {
    if blocking && let Some(pause) = &opts.dispatch_paused {
        pause.cancel();
    }
    if opts.managed.is_none() {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            cancel_remote(opts.port, task_id, false),
        )
        .await;
    }
}

async fn wait_cancel_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn paused_before_send() -> DelegateError {
    DelegateError::new(
        DelegateErrorKind::WorkspaceConflict,
        "batch paused before dispatch",
    )
    .with_send_phase("not_sent")
}

async fn patch_batch_item(
    opts: &DelegateOptions,
    task_id: Option<&str>,
    target_id: Option<&str>,
    status: Option<&str>,
    send_phase: Option<&str>,
    worker_pid: Option<u32>,
    process_identity: Option<String>,
) -> Result<(), DelegateError> {
    let (Some(batch_id), Some(index)) = (opts.batch_id.as_deref(), opts.batch_index) else {
        return Ok(());
    };
    let mut payload = json!({ "index": index });
    if let Some(v) = task_id {
        payload["task_id"] = json!(v);
    }
    if let Some(v) = target_id {
        payload["target_id"] = json!(v);
    }
    if let Some(v) = status {
        payload["status"] = json!(v);
    }
    if let Some(v) = send_phase {
        payload["send_phase"] = json!(v);
    }
    if let Some(v) = worker_pid {
        payload["worker_pid"] = json!(v);
    }
    if let Some(v) = process_identity {
        payload["process_identity"] = json!(v);
    }
    let path = format!("/local/batches/{batch_id}/item");
    // A review shares the primary index. Its task id must never replace the writer's.
    if opts.model_source.as_deref() == Some("review") {
        if send_phase != Some("sending") {
            return Ok(());
        }
        payload = json!({"index": index, "check_review_dispatch": true});
    }
    match post_json::<Value>(opts.port, &path, &payload, Duration::from_secs(10)).await {
        Ok(reply) if reply["updated"] == true => Ok(()),
        result => {
            if let Some(pause) = &opts.dispatch_paused {
                pause.cancel();
            }
            let message = result
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| "missing acknowledgement".into());
            Err(DelegateError::new(
                DelegateErrorKind::GatewayUnreachable,
                format!("could not persist batch item {index}: {message}"),
            ))
        }
    }
}

pub(super) async fn execute_delegate_internal(
    opts: DelegateOptions,
) -> Result<DelegateReport, DelegateError> {
    let prepared = Box::pin(prepare_delegate(opts)).await?;
    Box::pin(execute_prepared(prepared)).await
}

pub(super) async fn prepare_delegate(
    mut opts: DelegateOptions,
) -> Result<PreparedDelegate, DelegateError> {
    if let Some(raw_tab_url) = opts.tab_url.as_deref() {
        let trimmed = raw_tab_url.trim();
        if trimmed.is_empty() || !is_gemini_host_url(trimmed) {
            return Err(DelegateError::new(
                DelegateErrorKind::LocalError,
                "--tab-url must be a valid https://gemini.google.com/... URL",
            ));
        }
        opts.tab_url = Some(trimmed.to_owned());
        opts.continue_chat = true;
    }
    if opts
        .template
        .is_some_and(crate::task_bus::TaskTemplate::is_read_only)
        && !opts.acceptance_commands.is_empty()
    {
        return Err(DelegateError::new(
            DelegateErrorKind::LocalError,
            "read-only task templates cannot run acceptance commands",
        ));
    }
    if opts.allow_concurrent {
        if opts.force {
            return Err(DelegateError::new(
                DelegateErrorKind::LocalError,
                "--concurrent cannot be combined with --force",
            ));
        }
        if opts.continue_chat || opts.tab_url.is_some() {
            return Err(DelegateError::new(
                DelegateErrorKind::LocalError,
                "--concurrent cannot be combined with --continue or --tab-url",
            ));
        }
        let is_read_only = opts
            .template
            .is_some_and(crate::task_bus::TaskTemplate::is_read_only);
        if !is_read_only && !opts.managed.as_ref().is_some_and(|m| m.isolate) {
            return Err(DelegateError::new(
                DelegateErrorKind::LocalError,
                "concurrent write tasks require --isolate (or use --template recon/review for read-only)",
            ));
        }
    }
    if opts.model_source.is_none() {
        let source = if opts.task_reasoning.is_some() || !opts.web_model_candidates.is_empty() {
            "cli"
        } else {
            opts.web_model_candidates = super::environment_web_models();
            if opts.web_model_candidates.is_empty() {
                "automatic"
            } else {
                "environment"
            }
        };
        opts.model_source = Some(source.into());
    }
    if opts.task_reasoning.is_none()
        && opts.web_model_candidates.is_empty()
        && opts
            .ui_mode
            .as_deref()
            .is_some_and(|mode| ui_mode_matches(Some(mode), "task"))
    {
        opts.task_reasoning = Some(super::TaskReasoning::Auto);
    }
    if let Some(reasoning) = opts.task_reasoning {
        let reasoning = reasoning.resolve(&opts.prompt);
        opts.task_reasoning = Some(reasoning);
        opts.ui_mode = Some("task".to_owned());
        opts.web_model_candidates = vec![reasoning.web_model().to_owned()];
    }
    let selectors = DomSelectors::load_optional(opts.selectors_path.as_deref())
        .map_err(|err| DelegateError::new(DelegateErrorKind::LocalError, err.to_string()))?;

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
    if let Some(target_ws) = &opts.workspace {
        let canonical_target = match fs::canonicalize(target_ws) {
            Ok(p) if p.is_dir() => strip_verbatim_prefix(p),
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
        };
        let current_norm = workspace_root
            .as_deref()
            .and_then(|p| fs::canonicalize(p).ok())
            .map(strip_verbatim_prefix);
        let same = current_norm.as_ref().is_some_and(|cur| {
            if cfg!(windows) {
                cur.to_string_lossy()
                    .eq_ignore_ascii_case(&canonical_target.to_string_lossy())
            } else {
                cur == &canonical_target
            }
        });
        if !same {
            if opts.allow_concurrent {
                return Err(DelegateError::new(
                    DelegateErrorKind::WorkspaceConflict,
                    format!(
                        "cannot hot-switch shared gateway workspace to {} while allow_concurrent is active",
                        canonical_target.display()
                    ),
                ));
            }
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
                        .unwrap_or(canonical_target);
                    workspace_root = Some(new_root);
                }
                Err(err) => {
                    return Err(classify_http_error(
                        &err,
                        &format!(
                            "failed to switch workspace to {}",
                            canonical_target.display()
                        ),
                    ));
                }
            }
        }
    }

    let workspace_info =
        get_json::<WorkspaceInfoResponse>(opts.port, "/local/workspace", Duration::from_secs(3))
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
    redactor.redact_list(TextKind::Source, &mut opts.constraints);
    redactor.redact_list(TextKind::Source, &mut opts.acceptance_criteria);
    if let Some(feedback) = &mut opts.review_feedback {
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
    let use_local_acceptance = should_run_acceptance_locally(
        &opts.acceptance_commands,
        std::env::var("GEMLATCH_LOCAL_ACCEPTANCE").ok().as_deref(),
    );
    let mut submitted_acceptance_criteria = opts.acceptance_criteria.clone();
    let gateway_acceptance_commands: &[String] = if use_local_acceptance {
        submitted_acceptance_criteria.push(format!(
            "Host Watchdog will run these acceptance commands locally after report_task_done (do not block inside report_task_done): {}",
            opts.acceptance_commands.join(" && ")
        ));
        &[]
    } else {
        &opts.acceptance_commands
    };
    let mut submit_payload = json!({
        "prompt": opts.prompt,
        "mode": mode,
        "constraints": opts.constraints,
        "acceptance_criteria": submitted_acceptance_criteria,
        "acceptance_commands": gateway_acceptance_commands,
        "acceptance_cwd": opts.acceptance_cwd,
        "acceptance_timeout_sec": opts.acceptance_timeout_sec,
        "max_acceptance_retries": opts.max_acceptance_retries,
        "template": opts.template,
        "context_files": opts.context_files,
        "review_feedback": opts.review_feedback,
        "batch_id": opts.batch_id,
        "batch_index": opts.batch_index,
        "allowed_write_globs": opts.allowed_write_globs,
        "forbidden_paths": opts.forbidden_paths,
        "managed": opts.managed,
        "lease_owner": opts.lease_owner,
        "workspace_root": workspace_root,
        "force": opts.force,
        "allow_concurrent": opts.allow_concurrent,
        "require_task_id": opts.require_task_id,
    });
    if let Some(ref base_head) = opts.base_head {
        submit_payload["base_head"] = Value::String(base_head.clone());
    }
    let submitted = post_json::<SubmitResponse>(
        opts.port,
        "/local/tasks",
        &submit_payload,
        Duration::from_secs(if opts.managed.is_some() { 70 } else { 5 }),
    )
    .await
    .map_err(|err| classify_http_error(&err, "failed to submit task"))?;
    if submitted.prompt_truncated_bytes > 0 {
        eprintln!(
            "gemlatch: prompt truncated by {} source bytes",
            submitted.prompt_truncated_bytes
        );
    }
    if let Some(root) = &submitted.root {
        workspace_root = Some(root.clone());
    }
    if opts.managed.is_some() {
        opts.workspace = None;
        opts.persist_session &= submitted.isolation_branch.is_none();
    }
    let redaction_policy = workspace_info.ok();
    Ok(PreparedDelegate {
        opts,
        submitted,
        workspace_root,
        validated_attachments,
        selectors,
        targets,
        redaction_policy,
    })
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
    let pid = std::process::id();
    if let Err(error) = patch_batch_item(
        &opts,
        Some(&task_id),
        None,
        Some("preparing"),
        None,
        Some(pid),
        crate::runtime_state::process_identity(pid),
    )
    .await
    {
        handle_dispatch_error(&opts, &task_id, true).await;
        return Err(error.with_send_phase("not_sent"));
    }
    let task_scoped = opts.allow_concurrent.then_some(task_id.as_str());
    let base_head = submitted.base_head;
    let prompt_truncated_bytes = submitted.prompt_truncated_bytes;

    let build_cancelled_report =
        |chat_url: Option<String>, target_id: Option<String>, send_phase: &str| {
            let web_meta = WebSessionMeta {
                base_head: base_head.clone(),
                model_source: opts.model_source.clone(),
                prompt_truncated_bytes,
                target_id,
                send_phase: Some(send_phase.to_owned()),
                ..Default::default()
            };
            (chat_url, web_meta)
        };

    if opts
        .cancel_token
        .as_ref()
        .is_some_and(|ct| ct.is_cancelled())
    {
        let _ = cancel_remote(opts.port, &task_id, true).await;
        let (chat_url, web_meta) = build_cancelled_report(None, None, "not_sent");
        let ctx = ReportContext {
            task_id: &task_id,
            started,
            chat_url,
            web_meta: &web_meta,
            requested_models: &opts.web_model_candidates,
            envelope: None,
            workspace_root: workspace_root.as_deref(),
            report_path_override: opts.report_path.as_deref(),
            redactor: &redactor,
        };
        return Ok(build_final_report(
            &ctx,
            TaskStatus::Cancelled,
            None,
            Some("Cancelled by cancellation token".into()),
        )
        .await);
    }

    let session = if opts.continue_chat {
        let loaded = match task_scoped {
            Some(tid) => workspace_root
                .as_deref()
                .and_then(|root| load_session_for_task(root, tid)),
            None => workspace_root.as_deref().and_then(load_session),
        };
        match opts.tab_url.as_deref() {
            Some(req_url) => loaded.filter(|s| gemini_tab_urls_match(&s.chat_url, req_url)),
            None => loaded,
        }
    } else {
        None
    };
    let targets = if opts.allow_concurrent {
        list_targets(opts.cdp_port, Duration::from_secs(3))
            .await
            .unwrap_or(targets)
    } else {
        targets
    };
    let lease_ttl_sec = opts.timeout_sec.saturating_add(300).max(300);
    let ui_lock_timeout = if opts.allow_concurrent {
        Duration::from_secs(opts.timeout_sec.clamp(60, 240))
    } else {
        Duration::from_secs(60)
    };
    let open_tab_lock_timeout = if opts.allow_concurrent {
        ui_lock_timeout
    } else {
        Duration::from_secs(30)
    };
    let dispatch_wait_started = Instant::now();
    let (target, skip_mention, opened_new_tab, _target_lease) = match select_or_open_leased_tab(
        opts.cdp_port,
        &targets,
        session.as_ref(),
        opts.continue_chat,
        opts.tab_url.as_deref(),
        &selectors,
        &task_id,
        opts.batch_id.as_deref(),
        lease_ttl_sec,
        open_tab_lock_timeout,
    )
    .await
    {
        Ok(quad) => quad,
        Err(err) => {
            handle_dispatch_error(&opts, &task_id, true).await;
            return Err(DelegateError::new(DelegateErrorKind::CdpUnavailable, err));
        }
    };
    let Some(ws_url) = target.web_socket_debugger_url.as_deref() else {
        if opened_new_tab {
            let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
        }
        handle_dispatch_error(&opts, &task_id, true).await;
        return Err(DelegateError::new(
            DelegateErrorKind::CdpUnavailable,
            "selected Chrome tab has no webSocketDebuggerUrl",
        ));
    };
    let pause = opts.dispatch_paused.clone().unwrap_or_default();
    let ui_guard_res = if let Some(ref ct) = opts.cancel_token {
        if ct.is_cancelled() {
            None
        } else {
            tokio::select! {
                biased;
                _ = ct.cancelled() => None,
                _ = pause.cancelled() => {
                    if opened_new_tab {
                        let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
                    }
                    handle_dispatch_error(&opts, &task_id, false).await;
                    return Err(paused_before_send());
                }
                res = CdpUiDispatchGuard::acquire(opts.cdp_port, ui_lock_timeout) => Some(res),
            }
        }
    } else {
        Some(CdpUiDispatchGuard::acquire(opts.cdp_port, ui_lock_timeout).await)
    };
    let ui_guard = match ui_guard_res {
        None => {
            if opened_new_tab {
                let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
            }
            let _ = cancel_remote(opts.port, &task_id, true).await;
            let (chat_url, web_meta) = build_cancelled_report(
                Some(target.url.clone()),
                Some(target.id.clone()),
                "not_sent",
            );
            let ctx = ReportContext {
                task_id: &task_id,
                started,
                chat_url,
                web_meta: &web_meta,
                requested_models: &opts.web_model_candidates,
                envelope: None,
                workspace_root: workspace_root.as_deref(),
                report_path_override: opts.report_path.as_deref(),
                redactor: &redactor,
            };
            let report = build_final_report(
                &ctx,
                TaskStatus::Cancelled,
                None,
                Some("Cancelled by cancellation token".into()),
            )
            .await;
            return Ok(finalize_early_report(
                report,
                started,
                dispatch_wait_started,
            ));
        }
        Some(Ok(guard)) => guard,
        Some(Err(err)) => {
            if opened_new_tab {
                let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
            }
            handle_dispatch_error(&opts, &task_id, true).await;
            return Err(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!("failed to acquire CDP UI dispatch lock: {err}"),
            ));
        }
    };
    // Best-effort bring tab forward so Chrome does not throttle cold-start hydration.
    let _ = activate_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
    let cdp = match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
        Ok(c) => c,
        Err(err) => {
            drop(ui_guard);
            if opened_new_tab {
                let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
            }
            handle_dispatch_error(&opts, &task_id, true).await;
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
        web_meta: WebSessionMeta {
            base_head,
            model_source: opts.model_source.clone(),
            prompt_truncated_bytes,
            target_id: Some(target.id.clone()),
            ..Default::default()
        },
        workspace_root: workspace_root.as_deref(),
        validated_attachments: &validated_attachments,
        redactor: &redactor,
        started,
    };
    let prepare_outcome = if let Some(ct) = opts.cancel_token.clone() {
        tokio::select! {
            biased;
            _ = ct.cancelled() => None,
            res = Box::pin(page.prepare_and_send(session.as_ref(), skip_mention)) => Some(res),
        }
    } else {
        Some(Box::pin(page.prepare_and_send(session.as_ref(), skip_mention)).await)
    };
    let baseline = match prepare_outcome {
        None => {
            drop(ui_guard);
            let before_send = page.web_meta.send_phase.is_none();
            if before_send {
                page.web_meta.send_phase = Some("not_sent".into());
                if opened_new_tab {
                    let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
                }
            } else if page.web_meta.send_phase.as_deref() == Some("sending") {
                page.web_meta.send_phase = Some("send_state_unknown".into());
                let _ = patch_batch_item(
                    &opts,
                    None,
                    None,
                    None,
                    Some("send_state_unknown"),
                    None,
                    None,
                )
                .await;
            }
            let _ = cancel_remote(opts.port, &task_id, true).await;
            let report = build_final_report(
                &page.report_context(None),
                TaskStatus::Cancelled,
                None,
                Some("Cancelled by cancellation token".into()),
            )
            .await;
            return Ok(finalize_early_report(
                report,
                started,
                dispatch_wait_started,
            ));
        }
        Some(Ok(baseline)) => {
            page.web_meta.send_phase = Some("sent".into());
            page.web_meta.target_id = Some(target.id.clone());
            ui_guard.release_after_send(opts.launch_stagger_ms).await;
            baseline
        }
        Some(Err(StartError::NeedsHuman {
            block,
            url,
            last_reply_preview,
        })) => {
            if let Some(pause) = &opts.dispatch_paused {
                pause.cancel();
            }
            drop(ui_guard);
            if !url.is_empty() {
                page.current_url = url;
            }
            page.web_meta
                .send_phase
                .get_or_insert_with(|| "not_sent".into());
            let report = page.finish_human(None, block, &last_reply_preview).await;
            if matches!(block, HumanBlock::ApprovalCard)
                && opts.persist_session
                && is_specific_gemini_chat_url(&page.current_url)
                && let Some(root) = page.workspace_root
            {
                let sess = page.session(target.id);
                let _ = match task_scoped {
                    Some(tid) => save_session_for_task(root, tid, &sess),
                    None => save_session(root, &sess),
                };
            }
            return Ok(finalize_early_report(
                report,
                started,
                dispatch_wait_started,
            ));
        }
        Some(Err(StartError::Delegate(err))) => {
            if super::batch::is_blocking_batch_exit(err.kind.exit_code())
                && let Some(pause) = &opts.dispatch_paused
            {
                pause.cancel();
            }
            drop(ui_guard);
            if opened_new_tab && err.send_phase.as_deref() != Some("send_state_unknown") {
                let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
            }
            handle_dispatch_error(&opts, &task_id, false).await;
            return Err(err);
        }
    };
    let cdp_dispatch_wait_ms = dispatch_wait_started.elapsed().as_millis() as u64;
    let target_id = target.id.clone();
    let mut session_state = page.session(target.id);
    let mut last_saved_url = if is_specific_gemini_chat_url(&session_state.chat_url) {
        session_state.chat_url.clone()
    } else {
        String::new()
    };
    if opts.persist_session
        && let Some(root) = workspace_root.as_deref()
    {
        let _ = match task_scoped {
            Some(tid) => save_session_for_task(root, tid, &session_state),
            None => save_session(root, &session_state),
        };
    }

    let generation_started = Instant::now();
    let mut report = match Box::pin(watchdog_loop(
        page,
        baseline,
        submitted.seq,
        &mut session_state,
        &mut last_saved_url,
    ))
    .await
    {
        Ok(report) => {
            if opened_new_tab
                && matches!(
                    report.status,
                    TaskStatus::TimedOut | TaskStatus::Failed | TaskStatus::Cancelled
                )
            {
                close_leaked_tab_if_safe(opts.cdp_port, &target_id).await;
            }
            report
        }
        Err(err) => {
            if opened_new_tab {
                close_leaked_tab_if_safe(opts.cdp_port, &target_id).await;
            }
            return Err(err);
        }
    };
    let generation_elapsed_ms = generation_started.elapsed().as_millis() as u64;
    report.metrics.cdp_dispatch_wait_ms = cdp_dispatch_wait_ms;
    report.metrics.generation_ms =
        generation_elapsed_ms.saturating_sub(report.metrics.acceptance_ms);
    let use_local_acceptance = should_run_acceptance_locally(
        &opts.acceptance_commands,
        std::env::var("GEMLATCH_LOCAL_ACCEPTANCE").ok().as_deref(),
    );
    if use_local_acceptance && report.status == TaskStatus::Completed {
        eprintln!(
            "gemlatch: running {} acceptance command(s) locally in Watchdog (GEMLATCH_LOCAL_ACCEPTANCE=1)...",
            opts.acceptance_commands.len()
        );
        let local_res = run_local_acceptance_commands(&opts, workspace_root.as_deref()).await;
        report.acceptance_attempts = 1;
        report.metrics.acceptance_ms = local_res.duration_ms;
        report.acceptance_summary = local_res.summary_lines;
        if local_res.all_passed {
            report.acceptance_passed = Some(true);
        } else {
            report.acceptance_passed = Some(false);
            report.status = TaskStatus::Failed;
            report.exit_code = EXIT_FAILED;
            report.exit_reason = exit_reason_for_code(EXIT_FAILED).to_owned();
            report.blockers.extend(local_res.blockers);
            if !report.summary.is_empty() {
                report.summary = format!(
                    "Local Watchdog acceptance failed after agent completion. Agent summary: {}",
                    report.summary
                );
            } else {
                report.summary = "Local Watchdog acceptance failed.".to_owned();
            }
        }
    }
    report.metrics.total_ms = started.elapsed().as_millis() as u64;
    update_persisted_full_report(&mut report);

    if opts.cross_review && report.status == TaskStatus::Completed {
        let review = Box::pin(run_cross_review(&opts, &report, workspace_root.as_deref())).await;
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
        report.metrics.total_ms = started.elapsed().as_millis() as u64;
        update_persisted_full_report(&mut report);
    }

    Ok(report)
}

fn finalize_early_report(
    mut report: DelegateReport,
    started: Instant,
    dispatch_wait_started: Instant,
) -> DelegateReport {
    report.metrics.cdp_dispatch_wait_ms = dispatch_wait_started.elapsed().as_millis() as u64;
    report.metrics.total_ms = started.elapsed().as_millis() as u64;
    update_persisted_full_report(&mut report);
    report
}

impl DelegatePage<'_> {
    async fn acquire_follow_up_guard(&self) -> Option<CdpUiDispatchGuard> {
        let pause = self.opts.dispatch_paused.clone().unwrap_or_default();
        let cancel = self.opts.cancel_token.clone().unwrap_or_default();
        tokio::select! {
            biased;
            _ = pause.cancelled() => None,
            _ = cancel.cancelled() => None,
            guard = CdpUiDispatchGuard::acquire(self.opts.cdp_port, Duration::from_secs(30)) => guard.ok(),
        }
    }

    async fn prepare_and_send(
        &mut self,
        session: Option<&DelegateSession>,
        skip_mention: bool,
    ) -> Result<ReplyBaseline, StartError> {
        let Self {
            opts,
            cdp,
            selectors,
            task_id,
            current_url,
            web_meta,
            validated_attachments,
            started,
            ..
        } = self;
        let ready_timeout = resolve_ready_timeout();
        let ready_deadline = Instant::now() + ready_timeout;
        let has_gates = opts.ui_mode.is_some() || !opts.web_model_candidates.is_empty();
        let mut interactive_ready_streak: u8 = 0;
        let mut complete_without_gates_since: Option<Instant> = None;
        let mut baseline = loop {
            if opts
                .dispatch_paused
                .as_ref()
                .is_some_and(|pause| pause.is_cancelled())
            {
                return Err(StartError::Delegate(paused_before_send()));
            }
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

            if probe.input_ready && fresh_chat_ok && !probe.generating {
                if page_complete {
                    if gates_mounted {
                        let baseline = ReplyBaseline::from(&probe);
                        web_meta.ui_mode = probe.ui_mode;
                        web_meta.web_model = probe.web_model;
                        break baseline;
                    }
                    let first_seen = *complete_without_gates_since.get_or_insert_with(Instant::now);
                    if first_seen.elapsed() >= Duration::from_secs(5) {
                        let baseline = ReplyBaseline::from(&probe);
                        web_meta.ui_mode = probe.ui_mode;
                        web_meta.web_model = probe.web_model;
                        break baseline;
                    }
                } else if page_interactive {
                    // Heavy promo assets on Gemini landing pages can keep readyState="interactive"
                    // while Angular is still hydrating submit handlers. Wait longer (~10s) when
                    // the top-bar model selector has not mounted yet (`web_model` is None), and
                    // ~3.2s once mounted, so Send clicks are not swallowed on cold `/app` tabs.
                    interactive_ready_streak = interactive_ready_streak.saturating_add(1);
                    let required_streak = interactive_ready_required_streak(probe.web_model.is_some());
                    let interactive_ok =
                        interactive_ready_streak >= required_streak && (!has_gates || gates_mounted);
                    if interactive_ok {
                        let baseline = ReplyBaseline::from(&probe);
                        web_meta.ui_mode = probe.ui_mode;
                        web_meta.web_model = probe.web_model;
                        break baseline;
                    }
                }
            } else {
                interactive_ready_streak = 0;
            }
            if Instant::now() >= ready_deadline {
                return Err(StartError::Delegate(DelegateError::new(
                    DelegateErrorKind::CdpUnavailable,
                    format!(
                        "Gemini Web input box did not become ready within {}s (ready_state={:?}, input_ready={}, generating={}, ui_mode={:?}, web_model={:?}, url={:?})",
                        ready_timeout.as_secs(),
                        probe.ready_state,
                        probe.input_ready,
                        probe.generating,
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
            baseline = ReplyBaseline {
                replies: verify.reply_count,
                fingerprint: verify.last_reply_fingerprint,
                last_len: verify.last_reply_len,
            };
        }

        if let Some(model) = web_meta.web_model.as_deref() {
            super::worker::ensure_observed_model_ready(opts.port, model)
                .await
                .map_err(StartError::Delegate)?;
        }

        if warmup_new_chat_from_env()
            && !skip_mention
            && opts.mention.as_deref().is_some_and(|m| !m.trim().is_empty())
            && !is_specific_gemini_chat_url(current_url)
        {
            let warmup_started = Instant::now();
            let work_deadline = compute_work_deadline(*started, parse_total_budget_sec());
            if let Some(warmup_cap) = cap_warmup_duration(warmup_started, work_deadline) {
            emit_phase_event(
                "warmup_started",
                Some(0),
                Some(current_url.as_str()),
                started.elapsed().as_millis() as u64,
                Some(&format!("cap={}s", warmup_cap.as_secs())),
            );
            eprintln!(
                "[GemLatch] Warming up blank new chat before @mention (GEMLATCH_WARMUP_NEW_CHAT=1, cap={}s)...",
                warmup_cap.as_secs()
            );
            send_prompt(cdp, selectors, None, "Reply with OK.")
                .await
                .map_err(StartError::from_dom)?;
            let warmup_deadline = warmup_started + warmup_cap;
            let mut stopped_once = false;
            let mut settled_probe: Option<PageProbe> = None;
            while Instant::now() < warmup_deadline {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let probe = probe_unblocked_page(cdp, selectors)
                    .await
                    .map_err(StartError::from_dom)?;
                if is_specific_gemini_chat_url(&probe.url) {
                    *current_url = probe.url.clone();
                    if !probe.generating && probe.input_ready {
                        settled_probe = Some(probe);
                        break;
                    }
                    if !stopped_once && warmup_started.elapsed() >= Duration::from_secs(20) {
                        stopped_once = true;
                        if let Ok(stopped) = click_stop_and_wait_idle(
                            cdp,
                            selectors,
                            current_url,
                            Duration::from_secs(5),
                        )
                        .await
                        {
                            if is_specific_gemini_chat_url(&stopped.url) {
                                *current_url = stopped.url.clone();
                            }
                            settled_probe = Some(stopped);
                            break;
                        }
                    }
                }
            }
            if let Some(p) = settled_probe {
                baseline = ReplyBaseline {
                    replies: p.reply_count,
                    fingerprint: p.last_reply_fingerprint,
                    last_len: p.last_reply_len,
                };
                emit_phase_event(
                    "warmup_settled",
                    Some(0),
                    Some(current_url.as_str()),
                    started.elapsed().as_millis() as u64,
                    None,
                );
                eprintln!(
                    "[GemLatch] Warm-up created chat session ({}); proceeding with @mention task trigger...",
                    current_url
                );
            } else {
                emit_phase_event(
                    "warmup_timeout",
                    Some(0),
                    Some(current_url.as_str()),
                    started.elapsed().as_millis() as u64,
                    Some(&format!("cap={}s", warmup_cap.as_secs())),
                );
                eprintln!(
                    "[GemLatch] Warm-up did not settle within {}s (url={}); continuing with @mention...",
                    warmup_cap.as_secs(),
                    current_url
                );
            }
            } else {
                emit_phase_event(
                    "warmup_skipped_budget",
                    Some(0),
                    Some(current_url.as_str()),
                    started.elapsed().as_millis() as u64,
                    None,
                );
                eprintln!(
                    "[GemLatch] Skipping blank new-chat warm-up due to low remaining total budget."
                );
            }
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
        if opts.require_task_id {
            trigger.push_str(&format!(
                " IMPORTANT: Concurrent swarm mode is active. Pass task_id=\"{task_id}\" in EVERY gemlatch tool call (including workspace_snapshot, code_outline, code_search, code_context, batch_read, git_diff, safe_patch, scoped_exec, shell_exec, rollback_last, read_image, and report_task_done)."
            ));
        }
        let trigger = self.redactor.redact(TextKind::Source, &trigger);
        if opts
            .dispatch_paused
            .as_ref()
            .is_some_and(|pause| pause.is_cancelled())
        {
            return Err(StartError::Delegate(paused_before_send()));
        }
        let before = prepare_prompt(cdp, selectors, mention_to_use, &trigger)
            .await
            .map_err(StartError::from_dom)?;
        if opts
            .dispatch_paused
            .as_ref()
            .is_some_and(|pause| pause.is_cancelled())
        {
            return Err(StartError::Delegate(paused_before_send()));
        }
        patch_batch_item(
            opts,
            Some(*task_id),
            web_meta.target_id.as_deref(),
            Some("running"),
            Some("sending"),
            None,
            None,
        )
        .await
        .map_err(|error| StartError::Delegate(error.with_send_phase("not_sent")))?;
        if opts
            .dispatch_paused
            .as_ref()
            .is_some_and(|pause| pause.is_cancelled())
        {
            return Err(StartError::Delegate(paused_before_send()));
        }
        web_meta.send_phase = Some("sending".into());
        if let Err(err) = submit_prepared_prompt(cdp, selectors, &before).await {
            web_meta.send_phase = Some("send_state_unknown".into());
            let _ = patch_batch_item(
                opts,
                None,
                None,
                None,
                Some("send_state_unknown"),
                None,
                None,
            )
            .await;
            return Err(match err {
                DomError::ApprovalRequired { .. } => StartError::from_dom(err),
                _ => StartError::Delegate(
                    DelegateError::new(
                        DelegateErrorKind::CdpUnavailable,
                        format!("failed to send trigger prompt: {err}"),
                    )
                    .with_send_phase("send_state_unknown"),
                ),
            });
        }
        web_meta.send_phase = Some("sent".into());
        if let Err(error) = patch_batch_item(opts, None, None, None, Some("sent"), None, None).await
        {
            web_meta.send_phase = Some("send_state_unknown".into());
            let _ = patch_batch_item(
                opts,
                None,
                None,
                None,
                Some("send_state_unknown"),
                None,
                None,
            )
            .await;
            return Err(StartError::Delegate(
                error.with_send_phase("send_state_unknown"),
            ));
        }
        Ok(baseline)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReplyBaseline {
    replies: usize,
    fingerprint: u32,
    last_len: usize,
}

impl From<&PageProbe> for ReplyBaseline {
    fn from(probe: &PageProbe) -> Self {
        Self {
            replies: probe.reply_count,
            fingerprint: probe.last_reply_fingerprint,
            last_len: probe.last_reply_len,
        }
    }
}

fn warmup_new_chat_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        let v = v.trim();
        v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    })
}

fn warmup_new_chat_from_env() -> bool {
    warmup_new_chat_enabled(std::env::var("GEMLATCH_WARMUP_NEW_CHAT").ok().as_deref())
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

fn has_successful_business_tool(hb: &McpHeartbeat) -> bool {
    hb.recent_tools
        .iter()
        .any(|rec| rec.ok && rec.tool != "get_pending_task" && rec.tool != "report_task_done")
}

struct ConnectingStallTracker {
    threshold: Option<Duration>,
    since: Option<Instant>,
    last_app: Option<String>,
    last_calls: u64,
    recoveries: u8,
}

impl ConnectingStallTracker {
    fn from_env() -> Self {
        let threshold = match std::env::var("GEMLATCH_CONNECTING_STALL_SEC") {
            Ok(raw) => match raw.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(secs) => Some(Duration::from_secs(secs.clamp(2, 300))),
                Err(_) => Some(Duration::from_secs(45)),
            },
            Err(_) => Some(Duration::from_secs(45)),
        };
        Self {
            threshold,
            since: None,
            last_app: None,
            last_calls: 0,
            recoveries: 0,
        }
    }

    fn observe(
        &mut self,
        probe: &PageProbe,
        has_new_reply: bool,
        envelope: Option<&TaskEnvelope>,
        now: Instant,
    ) -> Option<String> {
        let has_business_tool = envelope.is_some_and(|env| {
            has_successful_business_tool(&env.mcp_heartbeat)
        });
        if has_new_reply || has_business_tool {
            self.since = None;
            self.last_app = None;
            if let Some(env) = envelope {
                self.last_calls = env.mcp_heartbeat.total_calls_for_task;
            }
            return None;
        }
        let Some(app) = probe
            .connecting_to_app
            .as_deref()
            .filter(|_| probe.generating && !probe.approval_card_visible)
        else {
            self.since = None;
            if let Some(env) = envelope {
                self.last_calls = env.mcp_heartbeat.total_calls_for_task;
            }
            return None;
        };
        let gateway_idle = envelope.is_none_or(|env| {
            env.mcp_heartbeat.in_flight_calls == 0 && env.mcp_heartbeat.acceptance_in_flight == 0
        });
        if !gateway_idle {
            self.since = None;
            if let Some(env) = envelope {
                self.last_calls = env.mcp_heartbeat.total_calls_for_task;
            }
            return None;
        }
        self.last_app = Some(app.to_owned());
        let observed_calls = envelope.map_or(0, |env| env.mcp_heartbeat.total_calls_for_task);
        if observed_calls != self.last_calls {
            self.last_calls = observed_calls;
            self.since = Some(now);
            return None;
        }
        let started = *self.since.get_or_insert(now);
        let limit = self.threshold?;
        if self.recoveries == 0
            && now.saturating_duration_since(started) >= limit
            && envelope.is_none_or(|env| !recent_activity(&env.mcp_heartbeat, limit))
        {
            return Some(app.to_owned());
        }
        None
    }

    fn mark_recovery_attempted(&mut self) {
        self.recoveries = self.recoveries.saturating_add(1);
        self.since = None;
    }

    fn stalled_app(&self) -> Option<&str> {
        self.last_app.as_deref()
    }
}

fn build_connecting_resume_prompt(task_id: &str, read_only: bool, task_claimed: bool) -> String {
    match (read_only, task_claimed) {
        (true, true) => format!(
            "Resume task_id=\"{task_id}\" now: continue using read-only gemlatch tools (re-call `get_pending_task` with task_id=\"{task_id}\" only if needed) and wrap the result in your final message with the nonce delimiters."
        ),
        (true, false) => format!(
            "Resume task_id=\"{task_id}\" now: call `get_pending_task` with task_id=\"{task_id}\", use only read-only tools, and wrap the result in your final message with the nonce delimiters."
        ),
        (false, true) => format!(
            "Resume task_id=\"{task_id}\" now: continue executing the task with gemlatch tools (re-call `get_pending_task` with task_id=\"{task_id}\" only if needed) and call `report_task_done` with task_id=\"{task_id}\" when finished."
        ),
        (false, false) => format!(
            "Resume task_id=\"{task_id}\" now: call `get_pending_task` with task_id=\"{task_id}\", complete the task with gemlatch tools, and call `report_task_done` with task_id=\"{task_id}\" when finished."
        ),
    }
}

#[derive(Default)]
struct ReplyStability {
    previous: Option<(usize, usize, u32, String)>,
    idle_samples: u8,
    last_idle_sample_at: Option<Instant>,
    marked_since: Option<Instant>,
}

const MARKED_SAMPLE: Duration = Duration::from_millis(150);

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

    // A task-specific closing delimiter lets us recheck an idle DOM sooner.
    // Unmarked output always uses the normal three spaced idle samples.
    fn marked_ready(&mut self, probe: &PageProbe, nonce: Option<&str>, idle: bool) -> bool {
        if !idle
            || probe.generating
            || !nonce.is_some_and(|nonce| {
                let (_, end) = result_delimiters(nonce);
                probe.last_reply_preview.trim_end().ends_with(&end)
            })
        {
            self.marked_since = None;
            return false;
        }
        self.marked_since.get_or_insert_with(Instant::now).elapsed() >= MARKED_SAMPLE * 2
    }

    fn reset_idle(&mut self) {
        self.marked_since = None;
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

/// Acceptance may outlive execution, but its allowance is fixed at first observation.
fn parse_activity_extend_sec() -> u64 {
    std::env::var("GEMLATCH_ACTIVITY_EXTEND_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(0, 1800))
        .unwrap_or(300)
}

fn parse_max_timeout_sec(base_timeout_sec: u64) -> u64 {
    let floor = base_timeout_sec.max(5);
    let default_cap = floor.max(3600);
    std::env::var("GEMLATCH_MAX_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(floor, 86400))
        .unwrap_or(default_cap)
}

fn parse_stuck_reload_sec_from(raw: Option<&str>) -> Option<Duration> {
    let secs = match raw.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => return None,
        Some(v) => v.clamp(30, 900),
        None => 120,
    };
    Some(Duration::from_secs(secs))
}

fn parse_stuck_reload_sec() -> Option<Duration> {
    parse_stuck_reload_sec_from(std::env::var("GEMLATCH_STUCK_RELOAD_SEC").ok().as_deref())
}

/// Detects a desktop browser tab frozen in a "Connecting..." / generating state
/// after the backend stream has silently stalled or already finished server-side.
struct StuckStreamMonitor {
    threshold: Option<Duration>,
    max_reloads: u32,
    reloads_done: u32,
    stuck_since: Option<Instant>,
    last_reply_len: usize,
    last_reply_fingerprint: u32,
    last_total_calls: u64,
}

impl StuckStreamMonitor {
    fn new(threshold: Option<Duration>, max_reloads: u32) -> Self {
        Self {
            threshold,
            max_reloads,
            reloads_done: 0,
            stuck_since: None,
            last_reply_len: 0,
            last_reply_fingerprint: 0,
            last_total_calls: 0,
        }
    }

    fn reset(&mut self) {
        self.stuck_since = None;
    }

    fn reloads_done(&self) -> u32 {
        self.reloads_done
    }

    fn max_reloads(&self) -> u32 {
        self.max_reloads
    }

    fn threshold_secs(&self) -> u64 {
        self.threshold.map_or(0, |d| d.as_secs())
    }

    fn observe(
        &mut self,
        now: Instant,
        probe: &PageProbe,
        heartbeat: Option<&McpHeartbeat>,
    ) -> bool {
        let Some(threshold) = self.threshold else {
            return false;
        };
        if self.reloads_done >= self.max_reloads {
            self.stuck_since = None;
            return false;
        }
        let total_calls = heartbeat.map_or(0, |hb| hb.total_calls_for_task);
        let in_flight = heartbeat.is_some_and(|hb| hb.in_flight_calls > 0);
        let dom_changed = probe.last_reply_len != self.last_reply_len
            || probe.last_reply_fingerprint != self.last_reply_fingerprint;
        let mcp_progressed = total_calls > self.last_total_calls;
        if dom_changed {
            self.last_reply_len = probe.last_reply_len;
            self.last_reply_fingerprint = probe.last_reply_fingerprint;
        }
        if mcp_progressed {
            self.last_total_calls = total_calls;
        }
        if !probe.generating
            || probe.approval_card_visible
            || !is_specific_gemini_chat_url(&probe.url)
            || in_flight
            || dom_changed
            || mcp_progressed
        {
            self.stuck_since = None;
            return false;
        }
        let since = *self.stuck_since.get_or_insert(now);
        if now.duration_since(since) >= threshold {
            self.reloads_done += 1;
            self.stuck_since = None;
            return true;
        }
        false
    }
}

pub(super) fn phase_events_enabled_from(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub(super) fn format_phase_event_jsonl(
    ts_ms: u128,
    phase: &str,
    account: Option<u32>,
    url: Option<&str>,
    elapsed_ms: u64,
    detail: Option<&str>,
) -> String {
    json!({
        "ts_ms": ts_ms,
        "phase": phase,
        "account": account,
        "url": url,
        "elapsed_ms": elapsed_ms,
        "detail": detail,
    })
    .to_string()
}

pub(super) fn emit_phase_event(
    phase: &str,
    account: Option<u32>,
    url: Option<&str>,
    elapsed_ms: u64,
    detail: Option<&str>,
) {
    let to_stderr =
        phase_events_enabled_from(std::env::var("GEMLATCH_EVENTS_JSONL").ok().as_deref());
    let events_path = std::env::var("GEMLATCH_EVENTS_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if !to_stderr && events_path.is_none() {
        return;
    }
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let line = format_phase_event_jsonl(ts_ms, phase, account, url, elapsed_ms, detail);
    if to_stderr {
        eprintln!("{line}");
    }
    if let Some(path) = events_path {
        use std::io::Write;
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{line}");
        }
    }
}

pub(super) const CLEANUP_RESERVE_SECS: u64 = 15;
pub(super) const MIN_WARMUP_BUDGET_SECS: u64 = 20;
pub(super) const DEFAULT_WARMUP_MAX_SECS: u64 = 35;

pub(super) fn parse_total_budget_sec_from(raw: Option<&str>) -> Option<u64> {
    let secs = raw.and_then(|v| v.trim().parse::<u64>().ok())?;
    if secs == 0 {
        return None;
    }
    Some(secs.max(45))
}

pub(super) fn parse_total_budget_sec() -> Option<u64> {
    parse_total_budget_sec_from(std::env::var("GEMLATCH_TOTAL_BUDGET_SEC").ok().as_deref())
}

pub(super) fn compute_work_deadline(started: Instant, total_budget_sec: Option<u64>) -> Option<Instant> {
    total_budget_sec.map(|s| started + Duration::from_secs(s.saturating_sub(CLEANUP_RESERVE_SECS)))
}

pub(super) fn cap_warmup_duration(warmup_started: Instant, work_deadline: Option<Instant>) -> Option<Duration> {
    match work_deadline {
        Some(wd) => {
            let remaining = wd.saturating_duration_since(warmup_started);
            if remaining < Duration::from_secs(MIN_WARMUP_BUDGET_SECS) {
                None
            } else {
                Some(remaining.min(Duration::from_secs(DEFAULT_WARMUP_MAX_SECS)))
            }
        }
        None => Some(Duration::from_secs(DEFAULT_WARMUP_MAX_SECS)),
    }
}

pub(super) async fn close_leaked_tab_if_safe(cdp_port: u16, target_id: &str) {
    let Ok(targets) = list_targets(cdp_port, Duration::from_secs(2)).await else {
        return;
    };
    let page_count = targets.iter().filter(|t| t.target_type == "page").count();
    if page_count >= 2 && targets.iter().any(|t| t.id == target_id) {
        let _ = close_tab(cdp_port, target_id, Duration::from_secs(2)).await;
        emit_phase_event("tab_closed", None, None, 0, Some(target_id));
    }
}

fn parse_blank_chat_stall_sec_from(raw: Option<&str>) -> Option<Duration> {
    let secs = match raw.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => return None,
        Some(v) => v.clamp(15, 600),
        None => 120,
    };
    Some(Duration::from_secs(secs))
}

fn parse_blank_chat_stall_sec() -> Option<Duration> {
    parse_blank_chat_stall_sec_from(std::env::var("GEMLATCH_BLANK_CHAT_STALL_SEC").ok().as_deref())
}

/// Detects a brand-new chat tab stuck on a non-specific `/app` URL in `generating=true`
/// with 0 replies, 0 MCP calls, and no "Connecting to ..." banner (which falls between
/// `StuckStreamMonitor` and `ConnectingStallTracker`) so the task fails fast for retry
/// instead of waiting 400+ seconds for the gateway zombie reaper.
struct BlankNewChatStallTracker {
    threshold: Option<Duration>,
    stuck_since: Option<Instant>,
}

impl BlankNewChatStallTracker {
    fn new(threshold: Option<Duration>) -> Self {
        Self {
            threshold,
            stuck_since: None,
        }
    }

    fn reset(&mut self) {
        self.stuck_since = None;
    }

    fn threshold_secs(&self) -> u64 {
        self.threshold.map_or(0, |d| d.as_secs())
    }

    fn observe(
        &mut self,
        now: Instant,
        probe: &PageProbe,
        heartbeat: Option<&McpHeartbeat>,
    ) -> bool {
        let Some(threshold) = self.threshold else {
            return false;
        };
        let mcp_idle_zero = heartbeat.is_none_or(|hb| {
            hb.total_calls_for_task == 0
                && hb.in_flight_calls == 0
                && hb.acceptance_in_flight == 0
        });
        let is_blank_generating = probe.generating
            && !probe.approval_card_visible
            && probe.connecting_to_app.is_none()
            && !is_specific_gemini_chat_url(&probe.url)
            && probe.reply_count == 0
            && probe.last_reply_len == 0
            && mcp_idle_zero;
        if !is_blank_generating {
            self.stuck_since = None;
            return false;
        }
        let since = *self.stuck_since.get_or_insert(now);
        now.duration_since(since) >= threshold
    }
}

/// Wall time identifies the phase start; monotonic time enforces the frozen deadline.
struct AcceptanceDeadline {
    execution: Instant,
    execution_unix: u64,
    max_execution: Instant,
    activity_extend_sec: u64,
    last_total_calls: u64,
    acceptance: Option<(u64, Instant)>,
}

impl AcceptanceDeadline {
    #[cfg(test)]
    fn new(now: Instant, unix_now: u64, timeout_sec: u64) -> Self {
        Self::with_activity_extension(now, unix_now, timeout_sec, 0, timeout_sec)
    }

    fn with_activity_extension(
        now: Instant,
        unix_now: u64,
        timeout_sec: u64,
        activity_extend_sec: u64,
        max_timeout_sec: u64,
    ) -> Self {
        let cap = max_timeout_sec.max(timeout_sec);
        Self {
            execution: now + Duration::from_secs(timeout_sec),
            execution_unix: unix_now.saturating_add(timeout_sec),
            max_execution: now + Duration::from_secs(cap),
            activity_extend_sec,
            last_total_calls: 0,
            acceptance: None,
        }
    }

    fn observe(
        &mut self,
        now: Instant,
        unix_now: u64,
        heartbeat: &McpHeartbeat,
        command_timeout_sec: u64,
        command_count: usize,
    ) -> Instant {
        if self.activity_extend_sec > 0
            && now < self.execution
            && (heartbeat.total_calls_for_task > self.last_total_calls
                || heartbeat.in_flight_calls > 0)
        {
            self.last_total_calls = self.last_total_calls.max(heartbeat.total_calls_for_task);
            let extended =
                (now + Duration::from_secs(self.activity_extend_sec)).min(self.max_execution);
            if extended > self.execution {
                let delta = extended.saturating_duration_since(self.execution).as_secs();
                self.execution = extended;
                self.execution_unix = self.execution_unix.saturating_add(delta);
            }
        }
        let start = heartbeat.acceptance_started_unix;
        if heartbeat.acceptance_in_flight == 0
            || start == 0
            || start > self.execution_unix
            || start > unix_now
        {
            return self.execution;
        }
        if self
            .acceptance
            .is_none_or(|(observed_start, _)| start > observed_start)
        {
            let allowance = command_timeout_sec
                .clamp(1, 600)
                .saturating_mul(command_count.clamp(1, 16) as u64)
                .min(3600)
                .saturating_add(30);
            let remaining = allowance.saturating_sub(unix_now.saturating_sub(start));
            let deadline = (now + Duration::from_secs(remaining))
                .min(self.execution + Duration::from_secs(allowance));
            self.acceptance = Some((start, deadline));
        }
        let deadline = self.acceptance.expect("acceptance deadline initialized").1;
        self.execution.max(deadline)
    }
}

async fn watchdog_loop(
    mut page: DelegatePage<'_>,
    mut baseline: ReplyBaseline,
    mut last_seq: u64,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
) -> Result<DelegateReport, DelegateError> {
    let timeout = page.opts.timeout_sec.max(5);
    let mut deadline = AcceptanceDeadline::with_activity_extension(
        Instant::now(),
        crate::runtime_state::unix_now(),
        timeout,
        parse_activity_extend_sec(),
        parse_max_timeout_sec(timeout),
    );
    let read_only = page.opts.template.is_some_and(TaskTemplate::is_read_only);
    let mut baseline_replies = baseline.replies;
    let mut baseline_fingerprint = baseline.fingerprint;
    let mut baseline_last_len = baseline.last_len;
    let mut stability = ReplyStability::default();
    let mut saved_partial_reply: Option<String> = None;
    let mut nudge_deadline: Option<Instant> = None;
    let mut connecting_stall = ConnectingStallTracker::from_env();
    let work_deadline = compute_work_deadline(page.started, parse_total_budget_sec());
    let mut last_envelope: Option<TaskEnvelope> = None;
    let mut round_deadline = match work_deadline {
        Some(wd) => deadline.execution.min(wd),
        None => deadline.execution,
    };
    let mut consecutive_auto_allows: u32 = 0;
    let mut stuck_monitor = StuckStreamMonitor::new(parse_stuck_reload_sec(), 2);
    let mut blank_chat_stall = BlankNewChatStallTracker::new(parse_blank_chat_stall_sec());
    let mut last_mcp_event_calls: u64 = 0;
    let mut last_mcp_event_at: Option<Instant> = None;

    loop {
        let iter_started = Instant::now();

        let wait_ms = if read_only && (last_envelope.is_none() || stability.marked_since.is_some())
        {
            MARKED_SAMPLE.as_millis()
        } else {
            2000
        };
        let wait_path = format!(
            "/local/tasks/{}/wait?timeout_ms={wait_ms}&after_seq={last_seq}",
            page.task_id
        );
        let wait_fut = async { Ok(observe_task(page.opts.port, &wait_path).await) };
        // Break out even when the gateway long poll has yet to return.
        let probe_fut = async {
            match observe_page(&mut page.cdp, page.selectors).await {
                Ok(probe) => match HumanBlock::from_probe(&probe.value) {
                    Some(block) => Err((block, probe.value)),
                    None => Ok(Ok(probe)),
                },
                result => Ok(result),
            }
        };
        let cancel_reason = if page.opts.cancel_token.is_some() {
            "Cancelled by cancellation token"
        } else {
            "Cancelled by Ctrl+C"
        };
        let cancel_fut = async {
            if let Some(ct) = page.opts.cancel_token.as_ref() {
                ct.cancelled().await;
            } else {
                wait_cancel_signal().await;
            }
        };
        let round = tokio::select! {
            _ = cancel_fut => {
                let _ = cancel_remote(page.opts.port, page.task_id, true).await;
                return Ok(build_final_report(
                    &page.report_context(last_envelope.as_ref()),
                    TaskStatus::Cancelled,
                    None,
                    Some(cancel_reason.into()),
                ).await);
            }
            result = tokio::time::timeout_at(round_deadline.into(),async { tokio::try_join!(wait_fut, probe_fut) }) => result,
        };
        let round = match round {
            Ok(result) => result,
            Err(_) => {
                // A tool may have begun acceptance while the page probe was stalled.
                let path = format!("/local/tasks/{}", page.task_id);
                if let Ok(env) = Box::pin(get_json::<TaskEnvelope>(
                    page.opts.port,
                    &path,
                    Duration::from_millis(500),
                ))
                .await
                {
                    if env.task.status.is_terminal() {
                        return Ok(build_final_report(
                            &page.report_context(Some(&env)),
                            env.task.status,
                            saved_partial_reply,
                            None,
                        )
                        .await);
                    }
                    round_deadline = deadline.observe(
                        Instant::now(),
                        crate::runtime_state::unix_now(),
                        &env.mcp_heartbeat,
                        env.task.acceptance_timeout_sec,
                        env.task.acceptance_commands.len(),
                    );
                    last_seq = env.seq;
                    last_envelope = Some(env);
                    if Instant::now() < round_deadline {
                        continue;
                    }
                }
                return Ok(finish_timeout(
                    &page,
                    last_envelope.as_ref(),
                    available_reply(stability.last_preview(), saved_partial_reply.as_deref()),
                    connecting_stall.stalled_app(),
                )
                .await);
            }
        };
        let (wait_res, probe_res) = match round {
            Ok(pair) => {
                consecutive_auto_allows = 0;
                pair
            }
            Err((block, probe)) => {
                if probe.web_model.is_some() {
                    page.web_meta.web_model = probe.web_model.clone();
                }
                page.observe_chat_url(&probe.url, session, last_saved_url);
                if matches!(block, HumanBlock::ApprovalCard)
                    && auto_allow_readonly_from_env()
                    && consecutive_auto_allows < 3
                {
                    if let Ok(Ok(Some(tool))) = tokio::time::timeout(
                        Duration::from_secs(5),
                        crate::gemini_dom::try_auto_allow_readonly_card(
                            &page.cdp,
                            page.selectors,
                            Some(page.task_id),
                        ),
                    )
                    .await
                    {
                        consecutive_auto_allows += 1;
                        eprintln!(
                            "[GemLatch] Auto-allowed read-only tool '{tool}' (GEMLATCH_AUTO_ALLOW_READONLY=1); resuming task {}...",
                            page.task_id
                        );
                        tokio::time::sleep(Duration::from_millis(800)).await;
                        stability.reset_idle();
                        stuck_monitor.reset();
                        blank_chat_stall.reset();
                        continue;
                    }
                }
                if matches!(block, HumanBlock::ApprovalCard) && page.opts.wait_for_approval {
                    let wait_sec = page.opts.approval_timeout_sec.max(5);
                    eprintln!(
                        "\x07[GemLatch] Action required: Gemini Web is showing an Allow/Deny approval card. Waiting up to {wait_sec}s for manual click (--wait-for-approval)..."
                    );
                    notify_approval_required();
                    let approval_deadline = Instant::now() + Duration::from_secs(wait_sec);
                    let mut cleared = false;
                    while Instant::now() < approval_deadline {
                        let sig_fut = async {
                            if let Some(ct) = page.opts.cancel_token.as_ref() {
                                ct.cancelled().await;
                            } else {
                                wait_cancel_signal().await;
                            }
                        };
                        tokio::select! {
                            _ = sig_fut => {
                                let _ = cancel_remote(page.opts.port, page.task_id, true).await;
                                return Ok(build_final_report(
                                    &page.report_context(last_envelope.as_ref()),
                                    TaskStatus::Cancelled,
                                    None,
                                    Some(cancel_reason.into()),
                                )
                                .await);
                            }
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        }
                        if let Ok(Ok(check)) = tokio::time::timeout(
                            Duration::from_secs(3),
                            crate::gemini_dom::probe_page(&page.cdp, page.selectors),
                        )
                        .await
                        {
                            page.observe_chat_url(&check.url, session, last_saved_url);
                            if !check.approval_card_visible {
                                cleared = true;
                                break;
                            }
                        }
                    }
                    if cleared {
                        eprintln!(
                            "[GemLatch] Approval card cleared; resuming task {}...",
                            page.task_id
                        );
                        stability.reset_idle();
                        stuck_monitor.reset();
                        blank_chat_stall.reset();
                        continue;
                    }
                }
                let fallback =
                    available_reply(&probe.last_reply_preview, saved_partial_reply.as_deref());
                return Ok(page
                    .finish_human(last_envelope.as_ref(), block, fallback)
                    .await);
            }
        };

        if let Ok(probe) = &probe_res {
            page.observe_chat_url(&probe.value.url, session, last_saved_url);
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
            return Ok(
                build_final_report(&page.report_context(Some(&env)), status, reply, None).await,
            );
        }
        let now = Instant::now();
        let effective_deadline = deadline.observe(
            now,
            crate::runtime_state::unix_now(),
            &env.mcp_heartbeat,
            env.task.acceptance_timeout_sec,
            env.task.acceptance_commands.len(),
        );
        last_envelope = Some(env);
        round_deadline = match work_deadline {
            Some(wd) => effective_deadline.min(wd),
            None => effective_deadline,
        };
        if now >= round_deadline {
            return Ok(finish_timeout(
                &page,
                last_envelope.as_ref(),
                available_reply(stability.last_preview(), saved_partial_reply.as_deref()),
                connecting_stall.stalled_app(),
            )
            .await);
        }

        let probe = match probe_res {
            Ok(probe) => probe,
            Err(err) => return Err(page.cdp_monitor_error(err).await),
        };
        if task.recovered || probe.recovered {
            stability.reset_idle();
        }
        let probe = probe.value;
        if probe.web_model.is_some() {
            page.web_meta.web_model = probe.web_model.clone();
        }
        let envelope = last_envelope.as_ref();
        let fallback = available_reply(&probe.last_reply_preview, saved_partial_reply.as_deref());

        let heartbeat_active = envelope.is_some_and(|env| {
            env.mcp_heartbeat.in_flight_calls > 0
                || (!read_only && recent_activity(&env.mcp_heartbeat, Duration::from_secs(15)))
        });
        // Gemini Web virtualizes the conversation and keeps at most ~10 rendered replies, so a
        // long `--continue` chat can hold `reply_count == baseline_replies` after a new reply
        // replaced the oldest one. Treat a changed last-reply fingerprint or length as a new
        // reply as well.
        let has_new_reply = (probe.reply_count > baseline_replies
            || (probe.reply_count > 0
                && (probe.last_reply_fingerprint != baseline_fingerprint
                    || probe.last_reply_len != baseline_last_len)))
            && (read_only || probe.last_reply_len > 0);

        if let Some(stalled_app) = connecting_stall.observe(&probe, has_new_reply, envelope, now)
            && round_deadline.saturating_duration_since(now) > Duration::from_secs(8)
        {
            connecting_stall.mark_recovery_attempted();
            let path = format!("/local/tasks/{}", page.task_id);
            let latest_env = Box::pin(get_json::<TaskEnvelope>(
                page.opts.port,
                &path,
                Duration::from_millis(500),
            ))
            .await
            .ok();
            if let Some(env) = &latest_env
                && env.task.status.is_terminal()
            {
                return Ok(build_final_report(
                    &page.report_context(Some(env)),
                    env.task.status,
                    saved_partial_reply,
                    None,
                )
                .await);
            }
            let still_idle = latest_env.as_ref().or(envelope).is_none_or(|env| {
                env.mcp_heartbeat.in_flight_calls == 0
                    && env.mcp_heartbeat.acceptance_in_flight == 0
                    && !has_successful_business_tool(&env.mcp_heartbeat)
            });
            if still_idle {
                let task_claimed = latest_env
                    .as_ref()
                    .or(envelope)
                    .is_some_and(|env| env.mcp_heartbeat.total_calls_for_task > 0);
                let resume_prompt =
                    build_connecting_resume_prompt(page.task_id, read_only, task_claimed);
                eprintln!(
                    "gemlatch: Gemini Web stalled on \"Connecting to {stalled_app}\" with idle MCP heartbeat; stopping wedged turn and resuming task_id=\"{}\" in place",
                    page.task_id
                );
                let recovery_res = match page.acquire_follow_up_guard().await {
                    Some(guard) => {
                        let stop_timeout = Duration::from_secs(6)
                            .min(round_deadline.saturating_duration_since(Instant::now()));
                        let res = match click_stop_and_wait_idle(
                            &page.cdp,
                            page.selectors,
                            &page.current_url,
                            stop_timeout,
                        )
                        .await
                        {
                            Ok(stopped_probe) => send_follow_up(
                                &page.cdp,
                                page.selectors,
                                &resume_prompt,
                            )
                            .await
                            .map(|()| stopped_probe),
                            Err(err) => Err(err),
                        };
                        guard.release_after_send(page.opts.launch_stagger_ms).await;
                        res
                    }
                    None => Err(DomError::SendFailed(String::new())),
                };
                match recovery_res {
                    Ok(stopped_probe) => {
                        baseline = ReplyBaseline::from(&stopped_probe);
                        baseline_replies = baseline.replies;
                        baseline_fingerprint = baseline.fingerprint;
                        baseline_last_len = baseline.last_len;
                        stability.reset_idle();
                        continue;
                    }
                    Err(DomError::ApprovalRequired {
                        url,
                        last_reply_preview,
                    }) => {
                        page.observe_chat_url(&url, session, last_saved_url);
                        let fb =
                            available_reply(&last_reply_preview, saved_partial_reply.as_deref());
                        return Ok(page
                            .finish_human(envelope, HumanBlock::ApprovalCard, fb)
                            .await);
                    }
                    Err(_) => {
                        stability.reset_idle();
                    }
                }
            }
        }
        if let Some(env) = envelope {
            let calls = env.mcp_heartbeat.total_calls_for_task;
            let should_emit = calls > 0
                && (last_mcp_event_calls == 0
                    || (calls != last_mcp_event_calls
                        && last_mcp_event_at.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(30))));
            if should_emit {
                last_mcp_event_calls = calls;
                last_mcp_event_at = Some(now);
                emit_phase_event(
                    "mcp_activity",
                    Some(0),
                    Some(probe.url.as_str()),
                    page.started.elapsed().as_millis() as u64,
                    Some(&format!("calls={calls}")),
                );
            }
        }
        let stable = stability.observe(&probe, has_new_reply, heartbeat_active);
        let nonce = envelope.and_then(|env| env.task.nonce.as_deref());
        let marked =
            read_only && stability.marked_ready(&probe, nonce, has_new_reply && !heartbeat_active);
        if !stable && !marked {
            if blank_chat_stall.observe(now, &probe, envelope.map(|env| &env.mcp_heartbeat)) {
                let path = format!("/local/tasks/{}", page.task_id);
                let latest_env = Box::pin(get_json::<TaskEnvelope>(
                    page.opts.port,
                    &path,
                    Duration::from_millis(500),
                ))
                .await
                .ok();
                if let Some(env) = &latest_env
                    && env.task.status.is_terminal()
                {
                    return Ok(build_final_report(
                        &page.report_context(Some(env)),
                        env.task.status,
                        saved_partial_reply,
                        None,
                    )
                    .await);
                }
                let still_zero_mcp = latest_env.as_ref().or(envelope).is_none_or(|env| {
                    env.mcp_heartbeat.total_calls_for_task == 0
                        && env.mcp_heartbeat.in_flight_calls == 0
                        && env.mcp_heartbeat.acceptance_in_flight == 0
                });
                if still_zero_mcp {
                    if let Ok(Ok(fresh)) = tokio::time::timeout(
                        Duration::from_secs(3),
                        crate::gemini_dom::probe_page(&page.cdp, page.selectors),
                    )
                    .await
                    {
                        page.observe_chat_url(&fresh.url, session, last_saved_url);
                        if is_specific_gemini_chat_url(&fresh.url)
                            || fresh.reply_count > 0
                            || !fresh.generating
                            || fresh.connecting_to_app.is_some()
                        {
                            blank_chat_stall.reset();
                            continue;
                        }
                    }
                    let secs = blank_chat_stall.threshold_secs();
                    emit_phase_event(
                        "blank_stall_detected",
                        Some(0),
                        Some(probe.url.as_str()),
                        page.started.elapsed().as_millis() as u64,
                        Some(&format!("stalled={secs}s")),
                    );
                    eprintln!(
                        "[GemLatch] Gemini Web stayed on blank new-chat page ({}) with generating=true, 0 replies, 0 MCP calls for {}s; stopping wedged turn and failing fast for retry...",
                        probe.url, secs
                    );
                    let _ = tokio::time::timeout(
                        Duration::from_secs(3),
                        click_stop_and_wait_idle(
                            &page.cdp,
                            page.selectors,
                            &page.current_url,
                            Duration::from_secs(3),
                        ),
                    )
                    .await;
                    return Ok(finish_blank_chat_stall(
                        &page,
                        latest_env.as_ref().or(envelope),
                        fallback,
                        secs,
                    )
                    .await);
                }
                blank_chat_stall.reset();
            }
            if stuck_monitor.observe(now, &probe, envelope.map(|env| &env.mcp_heartbeat)) {
                eprintln!(
                    "[GemLatch] Gemini Web tab appears stuck generating/connecting with no DOM or MCP progress for {}s on {}; reloading tab ({}/{})...",
                    stuck_monitor.threshold_secs(),
                    probe.url,
                    stuck_monitor.reloads_done(),
                    stuck_monitor.max_reloads(),
                );
                let _ = page.cdp.reload().await;
                let settle = Duration::from_secs(4)
                    .min(round_deadline.saturating_duration_since(Instant::now()));
                if !settle.is_zero() {
                    tokio::time::sleep(settle).await;
                }
                stability.reset_idle();
                continue;
            }
            let interval = if stability.marked_since.is_some() {
                MARKED_SAMPLE
            } else {
                Duration::from_millis(500)
            };
            sleep_remainder(
                iter_started,
                interval.min(round_deadline.saturating_duration_since(iter_started)),
            )
            .await;
            continue;
        }

        if read_only {
            let Some(nonce) = nonce else {
                sleep_remainder(
                    iter_started,
                    Duration::from_millis(500)
                        .min(round_deadline.saturating_duration_since(iter_started)),
                )
                .await;
                continue;
            };
            let Observation {
                value: (latest, reply),
                recovered,
            } = match tokio::time::timeout_at(
                round_deadline.into(),
                observe_reply(&mut page.cdp, page.selectors),
            )
            .await
            {
                Ok(Ok(observation)) => observation,
                Ok(Err(err)) => return Err(page.cdp_monitor_error(err).await),
                Err(_) => continue,
            };
            if recovered {
                stability.reset_idle();
            }
            page.observe_chat_url(&latest.url, session, last_saved_url);
            if let Some(block) = HumanBlock::from_probe(&latest) {
                let fallback = available_reply(&reply, saved_partial_reply.as_deref());
                return Ok(page.finish_human(envelope, block, fallback).await);
            }
            let still_new = latest.reply_count > baseline_replies
                || (latest.reply_count > 0
                    && (latest.last_reply_fingerprint != baseline_fingerprint
                        || latest.last_reply_len != baseline_last_len));
            let stable = stability.observe(&latest, still_new, false);
            let result = extract_nonce_result(&reply, nonce);
            let confirmed = marked
                && !recovered
                && result.is_some()
                && stability.marked_ready(&latest, Some(nonce), still_new);
            if !stable && !confirmed {
                sleep_remainder(
                    iter_started,
                    Duration::from_millis(500)
                        .min(round_deadline.saturating_duration_since(iter_started)),
                )
                .await;
                continue;
            }
            if let Some(result) = result {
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
            )
            .await;
            if !checkpoint.saved_to_requested_path {
                return Ok(finalize_nonce_report(&page, checkpoint.report).await);
            }
            let (open, close) = result_delimiters(nonce);
            let nudge = format!("Please resend the same result wrapped with {open} and {close}.");
            let follow_up_res = match page.acquire_follow_up_guard().await {
                Some(guard) => {
                    let res = send_follow_up(&page.cdp, page.selectors, &nudge).await;
                    guard.release_after_send(page.opts.launch_stagger_ms).await;
                    res
                }
                None => Err(DomError::SendFailed(String::new())),
            };
            match follow_up_res {
                Ok(()) => {
                    saved_partial_reply = Some(reply);
                    baseline = ReplyBaseline::from(&latest);
                    baseline_replies = baseline.replies;
                    baseline_fingerprint = baseline.fingerprint;
                    baseline_last_len = baseline.last_len;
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
            let full_reply = page.capture_reply(fallback).await;
            if looks_like_tool_call_limit(&full_reply)
                || looks_like_mcp_disconnected(&full_reply)
            {
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(finish_with_fallback(&page, envelope, fallback).await);
            }
            stability.reset_idle();
            nudge_deadline = Some(Instant::now() + Duration::from_secs(30));
            let nudge = nudge_prompt_for_reply(page.task_id, fallback);
            let nudge_res = match page.acquire_follow_up_guard().await {
                Some(guard) => {
                    let res = send_prompt(&page.cdp, page.selectors, None, &nudge).await;
                    guard.release_after_send(page.opts.launch_stagger_ms).await;
                    res
                }
                None => Err(DomError::SendFailed(String::new())),
            };
            if let Err(DomError::ApprovalRequired {
                url,
                last_reply_preview,
            }) = nudge_res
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
        sleep_remainder(
            iter_started,
            Duration::from_millis(500).min(round_deadline.saturating_duration_since(iter_started)),
        )
        .await;
    }
}

async fn finish_timeout(
    page: &DelegatePage<'_>,
    env: Option<&TaskEnvelope>,
    fallback: &str,
    connecting_stalled_app: Option<&str>,
) -> DelegateReport {
    let (reason, error_code): (String, &'static str) = match connecting_stalled_app {
        Some(app) => (
            format!(
                "Delegation timed out while Gemini Web remained stuck on \"Connecting to {app}\" with idle local MCP heartbeat (retry or use --task-reasoning everyday / Helium if Neon remains unresponsive)"
            ),
            "connecting_stalled",
        ),
        None => (
            "Delegation exceeded its execution or bounded acceptance deadline".into(),
            "timed_out",
        ),
    };
    let blockers = [reason.clone()];
    let (confirmation, reply) = tokio::join!(
        finalize_remote(
            page.opts.port,
            page.task_id,
            FinalizeRemoteInput {
                blockers: &blockers,
                abort_inflight: true,
                actual_model: page.web_meta.web_model.as_deref(),
                error_code: Some(error_code),
                duration_ms: Some(page.started.elapsed().as_millis() as u64),
                ..FinalizeRemoteInput::new(TaskStatus::TimedOut, &reason)
            }
        ),
        tokio::time::timeout(Duration::from_secs(1), page.capture_reply(fallback)),
    );
    let report = build_final_report(
        &page.report_context(env),
        TaskStatus::TimedOut,
        Some(reply.unwrap_or_else(|_| fallback.into())),
        Some(reason),
    )
    .await;
    confirmed_report(report, confirmation)
}

async fn finish_blank_chat_stall(
    page: &DelegatePage<'_>,
    env: Option<&TaskEnvelope>,
    fallback: &str,
    stall_secs: u64,
) -> DelegateReport {
    let reason = format!(
        "Gemini Web stayed on a blank new-chat page (generating=true, 0 replies, 0 MCP calls) for {stall_secs}s without creating a chat session; failed fast for retry"
    );
    let blockers = [reason.clone()];
    let (confirmation, reply) = tokio::join!(
        finalize_remote(
            page.opts.port,
            page.task_id,
            FinalizeRemoteInput {
                blockers: &blockers,
                abort_inflight: true,
                actual_model: page.web_meta.web_model.as_deref(),
                error_code: Some("blank_chat_stalled"),
                duration_ms: Some(page.started.elapsed().as_millis() as u64),
                ..FinalizeRemoteInput::new(TaskStatus::TimedOut, &reason)
            }
        ),
        tokio::time::timeout(Duration::from_secs(1), page.capture_reply(fallback)),
    );
    let report = build_final_report(
        &page.report_context(env),
        TaskStatus::TimedOut,
        Some(reply.unwrap_or_else(|_| fallback.into())),
        Some(reason),
    )
    .await;
    confirmed_report(report, confirmation)
}

async fn build_nonce_report(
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
            git_stat: ctx.git_stat().await,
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
    .await
    .report;
    finalize_nonce_report(page, report).await
}

fn confirmed_report(
    mut report: DelegateReport,
    confirmation: Result<TaskStatus, String>,
) -> DelegateReport {
    match confirmation {
        Ok(status) if status == report.status => return report,
        Ok(status) => {
            report.status = status;
            report.exit_code = super::exit_code_for_status(status);
            report.exit_reason = exit_reason_for_code(report.exit_code).into();
            report.summary = format!("Gateway confirmed task status {status:?}.");
            report.action_required = None;
            report.retry_after_sec = None;
        }
        Err(reason) => {
            report.status = TaskStatus::Failed;
            report.exit_code = super::EXIT_GATEWAY_UNREACHABLE;
            report.exit_reason = "finalization_unconfirmed".into();
            report.worker_error = Some(reason.clone());
            report.action_required = Some(reason);
        }
    }
    report.partial_output = true;
    update_persisted_full_report(&mut report);
    report
}

async fn finalize_nonce_report(page: &DelegatePage<'_>, report: DelegateReport) -> DelegateReport {
    let error_code = (report.status != TaskStatus::Completed)
        .then_some(report.exit_reason.as_str())
        .filter(|s| !s.is_empty());
    let confirmation = finalize_remote(
        page.opts.port,
        page.task_id,
        FinalizeRemoteInput {
            blockers: &report.blockers,
            risk_points: &report.risk_points,
            actual_model: report
                .web_model
                .as_deref()
                .or(page.web_meta.web_model.as_deref()),
            error_code,
            duration_ms: Some(report.duration_ms),
            ..FinalizeRemoteInput::new(report.status, &report.summary)
        },
    )
    .await;
    confirmed_report(report, confirmation)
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
    let git_stat = match git_stat {
        Some(stat) => stat.into(),
        None => page.report_context(envelope).git_stat().await,
    };
    let error_code = (status != TaskStatus::Completed).then_some(exit_reason_for_code(
        super::exit_code_for_status(status),
    ));
    let confirmation = finalize_remote(
        page.opts.port,
        page.task_id,
        FinalizeRemoteInput {
            changed_files: &sentinel.changed_files,
            verification: sentinel.verification.as_deref(),
            blockers: &blockers,
            questions: &sentinel.questions,
            risk_points: &risk_points,
            actual_model: page.web_meta.web_model.as_deref(),
            error_code,
            duration_ms: Some(page.started.elapsed().as_millis() as u64),
            ..FinalizeRemoteInput::new(status, &sentinel.summary)
        },
    )
    .await;
    let report = assemble_and_persist_reports(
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
    .report;
    confirmed_report(report, confirmation)
}

async fn finish_with_fallback(
    page: &DelegatePage<'_>,
    envelope: Option<&TaskEnvelope>,
    reply_preview: &str,
) -> DelegateReport {
    let reply = read_last_reply(&page.cdp, page.selectors).await.ok();
    let git_stat = page.report_context(envelope).git_stat().await;
    if let Some(sentinel) = matching_sentinel(page, reply.as_deref()) {
        return finish_with_sentinel(page, envelope, sentinel, reply.as_deref(), Some(&git_stat))
            .await;
    }

    let classified = classify_fallback_reply(reply.as_deref(), reply_preview, &git_stat);
    let reply = reply.unwrap_or_else(|| reply_preview.to_owned());
    let error_code = Some(exit_reason_for_code(super::exit_code_for_status(
        classified.status,
    )));
    let confirmation = finalize_remote(
        page.opts.port,
        page.task_id,
        FinalizeRemoteInput {
            blockers: &classified.blockers,
            questions: &classified.questions,
            actual_model: page.web_meta.web_model.as_deref(),
            error_code,
            duration_ms: Some(page.started.elapsed().as_millis() as u64),
            ..FinalizeRemoteInput::new(classified.status, classified.summary)
        },
    )
    .await;
    let report = assemble_and_persist_reports(
        &page.report_context(envelope),
        classified.status,
        ReportAssemblyInput {
            summary: classified.summary.into(),
            git_stat,
            questions: classified.questions,
            blockers: classified.blockers,
            web_reply_excerpt: Some(reply),
            allow_compact_excerpt: true,
            ..Default::default()
        },
    )
    .report;
    confirmed_report(report, confirmation)
}

fn interactive_ready_required_streak(model_mounted: bool) -> u8 {
    if model_mounted { 8 } else { 25 }
}

struct FallbackClassification {
    status: TaskStatus,
    summary: &'static str,
    questions: Vec<String>,
    blockers: Vec<String>,
}

fn looks_like_tool_call_limit(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("hit the tool-call limit")
        || lower.contains("reached the tool-call limit")
        || lower.contains("tool-call limit")
        || lower.contains("tool call limit")
        || lower.contains("blocked by tool-call limit")
        || trimmed.contains("工具调用次数已达上限")
        || trimmed.contains("工具调用已达上限")
        || trimmed.contains("调用次数已达上限")
        || trimmed.contains("本轮工具调用次数已达")
}

fn looks_like_mcp_disconnected(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let mentions_gemlatch_or_report = lower.contains("gemlatch")
        || lower.contains("report_task_done")
        || lower.contains("mcp server");
    let mentions_unavailable = lower.contains("is not available in this session")
        || lower.contains("not available in this session")
        || lower.contains("tool is not available")
        || lower.contains("server is connected")
        || trimmed.contains("当前会话中不可用")
        || trimmed.contains("工具在此会话中不可用");
    mentions_gemlatch_or_report && mentions_unavailable
}

fn looks_like_gemini_web_error(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 240 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("i seem to be encountering an error")
        || lower.contains("i encountered an error doing what you asked")
        || lower.contains("i'm having a hard time fulfilling your request")
        || lower.contains("i am having a hard time fulfilling your request")
        || lower.contains("i'm having trouble fulfilling your request")
        || lower.contains("i am having trouble fulfilling your request")
        || lower.contains("too many requests")
        || lower.contains("temporarily unavailable")
        || lower == "something went wrong"
        || lower.starts_with("something went wrong.")
        || lower.starts_with("something went wrong,")
        || lower.starts_with("something went wrong!")
        || lower.contains("there was an error generating a response")
        || lower.contains("an error occurred while generating")
        || lower.starts_with("出了点问题")
        || lower.starts_with("出错了，请稍后重试")
        || lower.starts_with("出错了,请稍后重试")
        || lower.starts_with("生成回答时出错")
        || lower.starts_with("暂时无法")
        || lower.starts_with("请求过于频繁")
}

fn nudge_prompt_for_reply(task_id: &str, reply_preview: &str) -> String {
    if looks_like_gemini_web_error(reply_preview) {
        format!(
            "The previous turn hit a Gemini Web error. Please continue task_id=\"{task_id}\" from where you left off (inspect existing workspace changes first so you do not repeat completed edits), finish any remaining steps, and call report_task_done when finished."
        )
    } else {
        format!("Please call report_task_done for task_id=\"{task_id}\" now.")
    }
}

fn classify_fallback_reply(
    reply: Option<&str>,
    reply_preview: &str,
    git_stat: &str,
) -> FallbackClassification {
    let effective = reply.unwrap_or(reply_preview);
    if looks_like_gemini_web_error(effective) {
        return FallbackClassification {
            status: TaskStatus::Failed,
            summary: "Gemini Web returned a transient backend error before calling report_task_done; see web_reply_excerpt and git_diff_stat.",
            questions: vec![],
            blockers: vec![effective.to_owned()],
        };
    }
    if looks_like_tool_call_limit(effective) {
        return FallbackClassification {
            status: TaskStatus::Failed,
            summary: "Gemini Web hit its per-turn tool-call limit before calling report_task_done; inspect partial edits and run remaining steps or split the task.",
            questions: vec![],
            blockers: vec!["Gemini Web hit per-turn tool-call limit before calling report_task_done.".to_owned()],
        };
    }
    if looks_like_mcp_disconnected(effective) {
        return FallbackClassification {
            status: TaskStatus::Failed,
            summary: "Gemini Web dropped the GemLatch MCP tool context in this session before calling report_task_done; re-dispatch in a new chat.",
            questions: vec![],
            blockers: vec!["GemLatch MCP tools were reported unavailable in this Gemini Web session.".to_owned()],
        };
    }

    let looks_like_question = (git_stat.trim().is_empty()
        || git_stat.starts_with("[Git status unavailable"))
        && reply.is_some_and(|text| text.trim_end().ends_with(['?', '？']));
    if looks_like_question {
        return FallbackClassification {
            status: TaskStatus::NeedsInput,
            summary: "Gemini Web asked a clarifying question; see web_reply_excerpt.",
            questions: vec![effective.to_owned()],
            blockers: vec![],
        };
    }

    FallbackClassification {
        status: TaskStatus::CompletedUnreported,
        summary: "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat.",
        questions: vec![],
        blockers: vec![],
    }
}

fn local_acceptance_enabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim),
        Some(v) if v == "1" || v.eq_ignore_ascii_case("true")
    )
}

fn auto_allow_readonly_enabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim),
        Some(v) if v == "1" || v.eq_ignore_ascii_case("true")
    )
}

fn auto_allow_readonly_from_env() -> bool {
    let env_val = std::env::var("GEMLATCH_AUTO_ALLOW_READONLY").ok();
    auto_allow_readonly_enabled(env_val.as_deref())
}

fn should_run_acceptance_locally(commands: &[String], env_val: Option<&str>) -> bool {
    local_acceptance_enabled(env_val)
        && !commands.is_empty()
        && !commands
            .iter()
            .any(|cmd| cmd.trim_start().starts_with("preset:"))
}

struct LocalAcceptanceOutcome {
    all_passed: bool,
    duration_ms: u64,
    summary_lines: Vec<String>,
    blockers: Vec<String>,
}

fn resolve_local_acceptance_cwd(
    workspace_root: Option<&Path>,
    acceptance_cwd: Option<&str>,
) -> Option<PathBuf> {
    match (workspace_root, acceptance_cwd) {
        (Some(root), Some(sub)) if !sub.trim().is_empty() => {
            let p = Path::new(sub);
            if p.is_absolute() {
                Some(p.to_path_buf())
            } else {
                Some(root.join(p))
            }
        }
        (Some(root), _) => Some(root.to_path_buf()),
        (None, Some(sub)) if !sub.trim().is_empty() => Some(PathBuf::from(sub)),
        (None, _) => None,
    }
}

async fn run_local_acceptance_commands(
    opts: &DelegateOptions,
    workspace_root: Option<&Path>,
) -> LocalAcceptanceOutcome {
    let started = Instant::now();
    let timeout = Duration::from_secs(opts.acceptance_timeout_sec.clamp(1, 600));
    let cwd = resolve_local_acceptance_cwd(workspace_root, opts.acceptance_cwd.as_deref());
    let mut all_passed = true;
    let mut summary_lines = Vec::with_capacity(opts.acceptance_commands.len());
    let mut blockers = Vec::new();

    for cmd_str in &opts.acceptance_commands {
        let mut cmd = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", cmd_str]);
            c
        } else {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", cmd_str]);
            c
        };
        if let Some(ref dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.kill_on_drop(true);
        let cmd_started = Instant::now();
        match tokio::time::timeout(timeout, cmd.output()).await {
            Ok(Ok(out)) => {
                let elapsed = cmd_started.elapsed().as_millis() as u64;
                let code = out.status.code();
                if out.status.success() {
                    summary_lines.push(format!("[PASS] ({elapsed}ms) {cmd_str}"));
                } else {
                    all_passed = false;
                    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    if !stderr.is_empty() {
                        if !combined.is_empty() && !combined.ends_with('\n') {
                            combined.push('\n');
                        }
                        combined.push_str(&stderr);
                    }
                    let tail = crate::compact::compact_command_output(&combined, 2048).text;
                    let line = format!("[FAIL exit={code:?}] ({elapsed}ms) {cmd_str}");
                    summary_lines.push(line.clone());
                    blockers.push(if tail.trim().is_empty() {
                        line
                    } else {
                        format!("{line}\n{tail}")
                    });
                }
            }
            Ok(Err(err)) => {
                all_passed = false;
                let line = format!("[ERROR] {cmd_str}: {err}");
                summary_lines.push(line.clone());
                blockers.push(line);
            }
            Err(_) => {
                all_passed = false;
                let line = format!("[TIMEOUT >{}s] {cmd_str}", timeout.as_secs());
                summary_lines.push(line.clone());
                blockers.push(line);
            }
        }
    }

    LocalAcceptanceOutcome {
        all_passed,
        duration_ms: started.elapsed().as_millis() as u64,
        summary_lines,
        blockers,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        AcceptanceDeadline, Duration, HumanBlock, Instant, McpHeartbeat, PageProbe, ReplyStability,
        BlankNewChatStallTracker, StuckStreamMonitor, parse_blank_chat_stall_sec_from,
        parse_stuck_reload_sec_from,
        TaskStatus, auto_allow_readonly_enabled, classify_fallback_reply, desktop_notify_disabled,
        interactive_ready_required_streak, local_acceptance_enabled, looks_like_gemini_web_error,
        looks_like_mcp_disconnected, looks_like_tool_call_limit, nudge_prompt_for_reply,
        resolve_local_acceptance_cwd, should_run_acceptance_locally, warmup_new_chat_enabled,
    };

    #[test]
    fn healthy_acceptance_extends_deadline_without_heartbeat_renewal() {
        let start = Instant::now();
        let mut budget = AcceptanceDeadline::new(start, 1000, 60);
        let mut heartbeat = McpHeartbeat {
            acceptance_in_flight: 1,
            acceptance_started_unix: 1050,
            ..Default::default()
        };
        // First fresh observation can arrive after the execution timeout.
        let deadline = budget.observe(start + Duration::from_secs(62), 1062, &heartbeat, 600, 2);
        assert_eq!(deadline, start + Duration::from_secs(1280));
        assert_eq!(
            budget.observe(start + Duration::from_secs(600), 1600, &heartbeat, 600, 2),
            deadline
        );
        // Concurrent reads cannot hide the dedicated acceptance state.
        heartbeat.last_tool_name = Some("batch_read".into());
        assert_eq!(
            budget.observe(start + Duration::from_secs(601), 1601, &heartbeat, 600, 2),
            deadline
        );
        // Wall-clock rollback cannot renew the same phase's frozen allowance.
        assert_eq!(
            budget.observe(start + Duration::from_secs(700), 1060, &heartbeat, 600, 2),
            deadline
        );
        assert!(start + Duration::from_secs(1281) > deadline);
    }

    #[test]
    fn acceptance_retry_before_execution_deadline_gets_its_own_bounded_phase() {
        let now = Instant::now();
        let mut budget = AcceptanceDeadline::new(now, 1000, 600);
        let mut heartbeat = McpHeartbeat {
            acceptance_in_flight: 1,
            acceptance_started_unix: 1010,
            ..Default::default()
        };
        let first = budget.observe(now + Duration::from_secs(11), 1011, &heartbeat, 600, 2);
        heartbeat.acceptance_started_unix = 1500;
        let second = budget.observe(now + Duration::from_secs(501), 1501, &heartbeat, 600, 2);
        assert!(second > first);
        assert_eq!(second, now + Duration::from_secs(1730));
        heartbeat.acceptance_started_unix = 1601;
        assert_eq!(
            budget.observe(now + Duration::from_secs(602), 1602, &heartbeat, 600, 2),
            now + Duration::from_secs(600)
        );
    }

    #[test]
    fn ordinary_activity_late_acceptance_and_finished_acceptance_do_not_extend() {
        let now = Instant::now();
        let mut budget = AcceptanceDeadline::new(now, 1000, 60);
        let mut heartbeat = McpHeartbeat {
            in_flight_calls: 3,
            completed_calls: 100,
            last_tool_name: Some("report_task_done".into()),
            ..Default::default()
        };
        let execution = now + Duration::from_secs(60);
        assert_eq!(budget.observe(now, 1000, &heartbeat, 600, 16), execution);
        heartbeat.acceptance_in_flight = 1;
        heartbeat.acceptance_started_unix = 1061;
        assert_eq!(
            budget.observe(now + Duration::from_secs(62), 1062, &heartbeat, 600, 16),
            execution
        );
        heartbeat.acceptance_started_unix = 1050;
        assert!(
            budget.observe(now + Duration::from_secs(63), 1063, &heartbeat, 600, 16) > execution
        );
        heartbeat.acceptance_in_flight = 0;
        assert_eq!(
            budget.observe(now + Duration::from_secs(64), 1064, &heartbeat, 600, 16),
            execution
        );
    }

    #[test]
    fn acceptance_budget_is_capped_and_expired_phase_cannot_gain_time() {
        let now = Instant::now();
        let heartbeat = McpHeartbeat {
            acceptance_in_flight: 1,
            acceptance_started_unix: 1050,
            ..Default::default()
        };
        let mut budget = AcceptanceDeadline::new(now, 1000, 60);
        assert_eq!(
            budget.observe(
                now + Duration::from_secs(62),
                1062,
                &heartbeat,
                u64::MAX,
                usize::MAX
            ),
            now + Duration::from_secs(3680)
        );
        let mut expired = AcceptanceDeadline::new(now, 1000, 60);
        let observed = now + Duration::from_secs(4000);
        assert_eq!(
            expired.observe(observed, 5000, &heartbeat, 600, 16),
            observed.min(now + Duration::from_secs(3690))
        );
    }

    #[test]
    fn activity_sliding_timeout_extends_on_mcp_calls_and_respects_cap() {
        let start = Instant::now();
        let mut budget = AcceptanceDeadline::with_activity_extension(start, 1000, 600, 300, 1200);
        // No activity: deadline stays at 600s.
        let idle = McpHeartbeat::default();
        assert_eq!(
            budget.observe(start + Duration::from_secs(500), 1500, &idle, 600, 1),
            start + Duration::from_secs(600)
        );
        // Active MCP tool call at 550s extends deadline to 550 + 300 = 850s.
        let active1 = McpHeartbeat {
            total_calls_for_task: 8,
            ..Default::default()
        };
        assert_eq!(
            budget.observe(start + Duration::from_secs(550), 1550, &active1, 600, 1),
            start + Duration::from_secs(850)
        );
        // Repeated observation without new calls or in-flight does not extend further.
        assert_eq!(
            budget.observe(start + Duration::from_secs(800), 1800, &active1, 600, 1),
            start + Duration::from_secs(850)
        );
        // Further calls before the 850s deadline extend to 820 + 300 = 1120s.
        let active2 = McpHeartbeat {
            total_calls_for_task: 14,
            ..Default::default()
        };
        assert_eq!(
            budget.observe(start + Duration::from_secs(820), 1820, &active2, 600, 1),
            start + Duration::from_secs(1120)
        );
        // Active work at 1050s (still before 1120s) is capped at 1200s, never past it.
        let active3 = McpHeartbeat {
            total_calls_for_task: 20,
            in_flight_calls: 1,
            ..Default::default()
        };
        assert_eq!(
            budget.observe(start + Duration::from_secs(1050), 2050, &active3, 600, 1),
            start + Duration::from_secs(1200)
        );
    }

    #[test]
    fn parse_timeout_sec_prefers_cli_then_env_then_default() {
        assert_eq!(super::super::parse_timeout_sec(Some(900), Some("1800")), 900);
        assert_eq!(super::super::parse_timeout_sec(None, Some("1800")), 1800);
        assert_eq!(super::super::parse_timeout_sec(None, None), 600);
        assert_eq!(super::super::parse_timeout_sec(None, Some("invalid")), 600);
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
    fn marked_reply_requires_matching_nonce_and_stable_idle_content() {
        let mut stability = ReplyStability::default();
        let mut probe = PageProbe {
            reply_count: 1,
            last_reply_preview: super::result_delimiters("one").1,
            ..Default::default()
        };
        assert!(!stability.observe(&probe, true, false));
        assert!(!stability.marked_ready(&probe, Some("one"), true));
        stability.marked_since = Some(Instant::now() - Duration::from_secs(1));
        assert!(stability.marked_ready(&probe, Some("one"), true));
        assert!(!stability.marked_ready(&probe, Some("two"), true));
        assert!(!stability.marked_ready(&probe, Some("one"), false));
        stability.marked_since = Some(Instant::now() - Duration::from_secs(1));
        probe.last_reply_fingerprint = 42;
        assert!(!stability.observe(&probe, true, false));
        assert!(!stability.marked_ready(&probe, Some("one"), true));
        probe.generating = true;
        assert!(!stability.marked_ready(&probe, Some("one"), true));
        assert!(stability.marked_since.is_none());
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
    fn gemini_web_error_is_classified_as_failed_not_needs_input() {
        let err_reply = "I seem to be encountering an error. Can I try something else for you?";
        let hard_time_reply =
            "I'm having a hard time fulfilling your request. Can I help you with something else instead?";
        assert!(looks_like_gemini_web_error(err_reply));
        assert!(looks_like_gemini_web_error(hard_time_reply));
        assert!(looks_like_gemini_web_error("Something went wrong. Please try again."));
        assert!(looks_like_gemini_web_error("出了点问题，请稍后重试。"));
        assert!(!looks_like_gemini_web_error(
            "Should I overwrite the existing config file?"
        ));
        assert!(!looks_like_gemini_web_error(&format!(
            "{} I seem to be encountering an error in the test fixture.",
            "a".repeat(250)
        )));

        let classified = classify_fallback_reply(Some(err_reply), err_reply, "");
        assert_eq!(classified.status, TaskStatus::Failed);
        assert!(classified.questions.is_empty());
        assert_eq!(classified.blockers, vec![err_reply]);

        let classified_ht = classify_fallback_reply(Some(hard_time_reply), hard_time_reply, "");
        assert_eq!(classified_ht.status, TaskStatus::Failed);
        assert!(classified_ht.questions.is_empty());
        assert_eq!(classified_ht.blockers, vec![hard_time_reply]);

        let question = "Should I keep the existing database schema?";
        let classified_q = classify_fallback_reply(Some(question), question, "");
        assert_eq!(classified_q.status, TaskStatus::NeedsInput);
        assert_eq!(classified_q.questions, vec![question]);
        assert!(classified_q.blockers.is_empty());
    }

    #[test]
    fn nudge_prompt_requests_recovery_after_gemini_web_error() {
        let err_nudge = nudge_prompt_for_reply(
            "task_123",
            "I seem to be encountering an error. Can I try something else for you?",
        );
        assert!(err_nudge.contains("continue task_id=\"task_123\""));
        assert!(err_nudge.contains("report_task_done"));

        let normal_nudge = nudge_prompt_for_reply("task_123", "All edits are done.");
        assert_eq!(
            normal_nudge,
            "Please call report_task_done for task_id=\"task_123\" now."
        );
    }

    #[test]
    fn interactive_ready_streak_waits_longer_before_model_mounts() {
        assert_eq!(interactive_ready_required_streak(false), 25);
        assert_eq!(interactive_ready_required_streak(true), 8);
    }

    #[test]
    fn local_acceptance_enabled_and_preset_guard() {
        for v in ["1", "true", "TRUE", "TrUe"] {
            assert!(local_acceptance_enabled(Some(v)), "{v}");
        }
        assert!(!local_acceptance_enabled(Some("0")));
        assert!(!local_acceptance_enabled(None));

        let empty: Vec<String> = Vec::new();
        assert!(!should_run_acceptance_locally(&empty, Some("1")));

        let shell_cmds = vec!["python3 build.py".to_owned()];
        assert!(should_run_acceptance_locally(&shell_cmds, Some("1")));
        assert!(!should_run_acceptance_locally(&shell_cmds, None));

        let preset_cmds = vec!["preset:cargo_test".to_owned()];
        assert!(!should_run_acceptance_locally(&preset_cmds, Some("1")));
    }

    #[test]
    fn resolve_local_acceptance_cwd_handles_relative_and_absolute() {
        let root = Path::new("/tmp/workspace");
        assert_eq!(
            resolve_local_acceptance_cwd(Some(root), None),
            Some(PathBuf::from("/tmp/workspace"))
        );
        assert_eq!(
            resolve_local_acceptance_cwd(Some(root), Some("sub/dir")),
            Some(PathBuf::from("/tmp/workspace/sub/dir"))
        );
        assert_eq!(
            resolve_local_acceptance_cwd(Some(root), Some("/abs/dir")),
            Some(PathBuf::from("/abs/dir"))
        );
    }

    #[test]
    fn auto_allow_readonly_env_flag_is_fail_closed() {
        for v in ["1", "true", "TRUE", "TrUe"] {
            assert!(auto_allow_readonly_enabled(Some(v)), "{v}");
        }
        for v in ["0", "false", "", "yes"] {
            assert!(!auto_allow_readonly_enabled(Some(v)), "{v}");
        }
        assert!(!auto_allow_readonly_enabled(None));
    }

    #[test]
    fn tool_call_limit_and_mcp_session_drop_classify_as_failed() {
        let zh_limit = format!(
            "已完成全部代码修改。由于本轮工具调用次数已达上限，尚未执行 assemble。{}",
            "x".repeat(400)
        );
        assert!(looks_like_tool_call_limit(&zh_limit));
        let en_limit = "I read the spec, but hit the tool-call limit before calling report_task_done.";
        assert!(looks_like_tool_call_limit(en_limit));
        assert!(!looks_like_tool_call_limit("All checks passed and edits are complete."));

        let c_limit = classify_fallback_reply(Some(&zh_limit), &zh_limit, "");
        assert_eq!(c_limit.status, TaskStatus::Failed);
        assert!(c_limit.summary.contains("tool-call limit"));

        let dropped = "The report_task_done tool (from gemlatch) is not available in this session, so I cannot mark task_123 as done.";
        assert!(looks_like_mcp_disconnected(dropped));
        assert!(!looks_like_mcp_disconnected(
            "This optional plugin is not available in this session."
        ));

        let c_drop = classify_fallback_reply(Some(dropped), dropped, "");
        assert_eq!(c_drop.status, TaskStatus::Failed);
        assert!(c_drop.summary.contains("MCP tool context"));
    }

    #[test]
    fn extract_approval_tool_parses_gemini_permission_cards() {
        let sample = "MY\n\nLet Gemini use report task done?\n\nChoose to let Gemini take action on this app without asking again.";
        assert_eq!(
            super::extract_approval_tool(sample).as_deref(),
            Some("report task done")
        );
        assert_eq!(
            super::extract_approval_tool("Let Gemini use safe_patch？").as_deref(),
            Some("safe_patch")
        );
        assert_eq!(
            super::extract_approval_tool("Tool: code search\nDeny\nAllow").as_deref(),
            Some("code_search")
        );
        assert_eq!(
            super::extract_approval_tool("plain reply without card"),
            None
        );
        assert_eq!(
            super::extract_approval_tool("Let Gemini use rm -rf /; bad?"),
            None
        );
    }

    #[test]
    fn parse_stuck_reload_sec_handles_default_disable_and_clamp() {
        assert_eq!(
            parse_stuck_reload_sec_from(None),
            Some(Duration::from_secs(120))
        );
        assert_eq!(parse_stuck_reload_sec_from(Some("0")), None);
        assert_eq!(
            parse_stuck_reload_sec_from(Some("10")),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            parse_stuck_reload_sec_from(Some("180")),
            Some(Duration::from_secs(180))
        );
        assert_eq!(
            parse_stuck_reload_sec_from(Some("5000")),
            Some(Duration::from_secs(900))
        );
        assert_eq!(
            parse_stuck_reload_sec_from(Some("bad")),
            Some(Duration::from_secs(120))
        );
    }

    #[test]
    fn stuck_stream_monitor_triggers_reload_after_threshold_and_respects_cap() {
        let mut monitor = StuckStreamMonitor::new(Some(Duration::from_secs(120)), 2);
        let t0 = Instant::now();
        let probe = PageProbe {
            url: "https://gemini.google.com/app/ebb05e0fdafde6dd?hl=en".into(),
            generating: true,
            last_reply_len: 100,
            last_reply_fingerprint: 7,
            ..Default::default()
        };
        let hb = McpHeartbeat {
            total_calls_for_task: 2,
            in_flight_calls: 0,
            ..Default::default()
        };

        // First observation seeds DOM/MCP baselines and does not trigger.
        assert!(!monitor.observe(t0, &probe, Some(&hb)));
        // Second observation starts the stuck timer.
        assert!(!monitor.observe(t0 + Duration::from_secs(1), &probe, Some(&hb)));
        assert!(!monitor.observe(t0 + Duration::from_secs(120), &probe, Some(&hb)));
        // Once >= 120s have elapsed with no progress, trigger reload #1.
        assert!(monitor.observe(t0 + Duration::from_secs(121), &probe, Some(&hb)));
        assert_eq!(monitor.reloads_done(), 1);

        // Reload #2 after another 120s of silence.
        assert!(!monitor.observe(t0 + Duration::from_secs(125), &probe, Some(&hb)));
        assert!(monitor.observe(t0 + Duration::from_secs(245), &probe, Some(&hb)));
        assert_eq!(monitor.reloads_done(), 2);

        // Cap reached: no third reload.
        assert!(!monitor.observe(t0 + Duration::from_secs(500), &probe, Some(&hb)));
        assert_eq!(monitor.reloads_done(), 2);
    }

    #[test]
    fn stuck_stream_monitor_resets_on_dom_progress_mcp_activity_or_non_chat_url() {
        let mut monitor = StuckStreamMonitor::new(Some(Duration::from_secs(60)), 2);
        let t0 = Instant::now();
        let mut probe = PageProbe {
            url: "https://gemini.google.com/app/abc123456789?hl=en".into(),
            generating: true,
            last_reply_len: 50,
            last_reply_fingerprint: 11,
            ..Default::default()
        };
        let mut hb = McpHeartbeat {
            total_calls_for_task: 1,
            in_flight_calls: 0,
            ..Default::default()
        };

        assert!(!monitor.observe(t0, &probe, Some(&hb)));
        assert!(!monitor.observe(t0 + Duration::from_secs(1), &probe, Some(&hb)));

        // In-flight MCP tool call resets timer.
        hb.in_flight_calls = 1;
        assert!(!monitor.observe(t0 + Duration::from_secs(50), &probe, Some(&hb)));
        hb.in_flight_calls = 0;

        // DOM reply growth resets timer.
        assert!(!monitor.observe(t0 + Duration::from_secs(55), &probe, Some(&hb)));
        probe.last_reply_len = 80;
        probe.last_reply_fingerprint = 12;
        assert!(!monitor.observe(t0 + Duration::from_secs(110), &probe, Some(&hb)));

        // Non-chat bare /app URL never reloads.
        let bare = PageProbe {
            url: "https://gemini.google.com/app?hl=en".into(),
            ..probe.clone()
        };
        assert!(!monitor.observe(t0 + Duration::from_secs(300), &bare, Some(&hb)));
        assert_eq!(monitor.reloads_done(), 0);
    }

    #[test]
    fn blank_chat_stall_sec_parser_handles_disable_clamp_and_default() {
        assert_eq!(parse_blank_chat_stall_sec_from(None), Some(Duration::from_secs(120)));
        assert_eq!(parse_blank_chat_stall_sec_from(Some("0")), None);
        assert_eq!(parse_blank_chat_stall_sec_from(Some("5")), Some(Duration::from_secs(15)));
        assert_eq!(parse_blank_chat_stall_sec_from(Some("90")), Some(Duration::from_secs(90)));
        assert_eq!(parse_blank_chat_stall_sec_from(Some("2000")), Some(Duration::from_secs(600)));
        assert_eq!(parse_blank_chat_stall_sec_from(Some("bad")), Some(Duration::from_secs(120)));
    }

    #[test]
    fn blank_new_chat_stall_tracker_triggers_on_bare_generating_and_resets_on_progress() {
        let mut tracker = BlankNewChatStallTracker::new(Some(Duration::from_secs(60)));
        let t0 = Instant::now();
        let blank_probe = PageProbe {
            url: "https://gemini.google.com/app?hl=en".into(),
            generating: true,
            reply_count: 0,
            last_reply_len: 0,
            ..Default::default()
        };
        let zero_hb = McpHeartbeat::default();

        // Starts timer at t0, does not trigger before threshold.
        assert!(!tracker.observe(t0, &blank_probe, Some(&zero_hb)));
        assert!(!tracker.observe(t0 + Duration::from_secs(59), &blank_probe, Some(&zero_hb)));
        // Triggers once >= 60s elapsed on blank generating page with 0 MCP calls.
        assert!(tracker.observe(t0 + Duration::from_secs(60), &blank_probe, Some(&zero_hb)));

        // Any chat URL creation, reply, MCP call, or Connecting banner resets the timer.
        let chat_probe = PageProbe {
            url: "https://gemini.google.com/app/abc123456789?hl=en".into(),
            ..blank_probe.clone()
        };
        assert!(!tracker.observe(t0 + Duration::from_secs(61), &chat_probe, Some(&zero_hb)));

        assert!(!tracker.observe(t0 + Duration::from_secs(62), &blank_probe, Some(&zero_hb)));
        let active_hb = McpHeartbeat {
            total_calls_for_task: 1,
            ..Default::default()
        };
        assert!(!tracker.observe(t0 + Duration::from_secs(125), &blank_probe, Some(&active_hb)));

        let connecting_probe = PageProbe {
            connecting_to_app: Some("GemLatch".into()),
            ..blank_probe.clone()
        };
        assert!(!tracker.observe(t0 + Duration::from_secs(130), &connecting_probe, Some(&zero_hb)));
    }

    #[test]
    fn phase_event_jsonl_serializes_expected_fields() {
        assert!(!super::phase_events_enabled_from(None));
        assert!(!super::phase_events_enabled_from(Some("0")));
        assert!(super::phase_events_enabled_from(Some("1")));
        assert!(super::phase_events_enabled_from(Some("TRUE")));
        let line = super::format_phase_event_jsonl(
            1767100123456,
            "warmup_started",
            Some(0),
            Some("https://gemini.google.com/app?hl=en"),
            1204,
            Some("cap=35s"),
        );
        let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["phase"], "warmup_started");
        assert_eq!(parsed["account"], 0);
        assert_eq!(parsed["elapsed_ms"], 1204);
        assert_eq!(parsed["detail"], "cap=35s");
    }

    #[test]
    fn total_budget_caps_warmup_and_work_deadline() {
        let start = Instant::now();
        assert_eq!(super::parse_total_budget_sec_from(None), None);
        assert_eq!(super::parse_total_budget_sec_from(Some("0")), None);
        assert_eq!(super::parse_total_budget_sec_from(Some("bad")), None);
        assert_eq!(super::parse_total_budget_sec_from(Some("10")), Some(45));
        assert_eq!(super::parse_total_budget_sec_from(Some("240")), Some(240));

        let wd = super::compute_work_deadline(start, Some(240)).unwrap();
        assert_eq!(wd.duration_since(start), Duration::from_secs(225));
        assert_eq!(super::cap_warmup_duration(start, Some(wd)), Some(Duration::from_secs(35)));
        assert_eq!(
            super::cap_warmup_duration(start + Duration::from_secs(200), Some(wd)),
            Some(Duration::from_secs(25))
        );
        assert_eq!(
            super::cap_warmup_duration(start + Duration::from_secs(210), Some(wd)),
            None
        );
    }

    #[test]
    fn warmup_new_chat_env_flag_is_fail_closed() {
        assert!(!warmup_new_chat_enabled(None));
        assert!(!warmup_new_chat_enabled(Some("")));
        assert!(!warmup_new_chat_enabled(Some("0")));
        assert!(!warmup_new_chat_enabled(Some("false")));
        assert!(warmup_new_chat_enabled(Some("1")));
        assert!(warmup_new_chat_enabled(Some("true")));
        assert!(warmup_new_chat_enabled(Some("YES")));
    }
}
