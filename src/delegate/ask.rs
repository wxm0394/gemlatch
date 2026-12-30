//! Lightweight pure-CDP `gemlatch ask` runner (no local MCP gateway or `@GemLatch` mention).
//!
//! Designed for secondary/free-plan Google accounts (e.g. `/u/1/app?hl=en` on Gemini Helium)
//! or quick stateless text tasks that run in parallel with `gemlatch delegate` on the same
//! Chrome/Brave CDP port without occupying the `3006` gateway task slot.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::budgets::{TASK_INPUT_BYTES, check_bytes, read_file};
use crate::cdp::{CdpClient, CdpTarget, close_tab, list_targets, open_tab};
use crate::gemini_dom::{
    DomSelectors, PageProbe, ensure_web_model_candidates, probe_page, read_last_reply, send_prompt,
};
use crate::runtime_state::new_managed_id;

use super::cdp_lease::{CdpTargetLease, CdpUiDispatchGuard};
use super::cleanup::{DeleteChatOutcome, delete_gemini_chat_via_cdp, extract_gemini_chat_id};
use super::session::{
    classify_dom_error, gemini_app_url_for_account, gemini_tab_urls_match,
    gemini_url_account_index, is_fresh_gemini_app_url, is_specific_gemini_chat_url,
    is_unhealthy_landing_title,
};
use super::{
    DelegateError, DelegateErrorKind, EXIT_COMPLETED, EXIT_TIMED_OUT, OutputFormat, emit_error_json,
};

const DEFAULT_ASK_TIMEOUT_SEC: u64 = 180;
const READY_WAIT_TIMEOUT_SEC: u64 = 30;
const POLL_INTERVAL_MS: u64 = 1000;
const STABLE_POLLS_REQUIRED: u8 = 3;
const STUCK_GENERATING_RELOAD_SEC: u64 = 60;
const MAX_STUCK_RELOADS: u8 = 1;

#[derive(Clone, Debug)]
pub struct AskOptions {
    pub prompt: String,
    pub context_files: Vec<PathBuf>,
    pub account: Option<u32>,
    pub cdp_port: u16,
    pub tab_url: Option<String>,
    pub web_model_candidates: Vec<String>,
    pub timeout_sec: u64,
    pub delete_chat_after: bool,
    pub keep_tab: bool,
    pub format: OutputFormat,
    pub selectors_path: Option<PathBuf>,
    pub apply: bool,
    pub workspace: Option<PathBuf>,
    pub acceptance_commands: Vec<String>,
    pub report_path: Option<PathBuf>,
}

#[derive(Debug)]
pub(super) struct AskResult {
    pub(super) account: u32,
    pub(super) chat_url: String,
    pub(super) web_model: Option<String>,
    pub(super) elapsed_ms: u64,
    pub(super) chat_deleted: bool,
    pub(super) reply: String,
}

pub(super) enum AskFailure {
    Delegate(DelegateError),
    TimedOut {
        message: String,
        chat_url: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReplyBaseline {
    reply_count: usize,
    last_reply_len: usize,
    last_reply_fingerprint: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct AskReplyTracker {
    baseline: ReplyBaseline,
    last_len: usize,
    last_fingerprint: u32,
    stable_polls: u8,
    stalled_since: Option<Instant>,
    reloads: u8,
}

impl AskReplyTracker {
    fn new(baseline: ReplyBaseline) -> Self {
        Self {
            baseline,
            last_len: baseline.last_reply_len,
            last_fingerprint: baseline.last_reply_fingerprint,
            stable_polls: 0,
            stalled_since: None,
            reloads: 0,
        }
    }

    fn has_new_reply(&self, probe: &PageProbe) -> bool {
        probe.last_reply_len > 0
            && (probe.reply_count > self.baseline.reply_count
                || probe.last_reply_fingerprint != self.baseline.last_reply_fingerprint
                || probe.last_reply_len != self.baseline.last_reply_len)
    }

    /// Returns `(settled, should_reload)` for the current poll sample.
    fn observe(&mut self, probe: &PageProbe, now: Instant) -> (bool, bool) {
        let progressed = probe.last_reply_len != self.last_len
            || probe.last_reply_fingerprint != self.last_fingerprint;
        if progressed {
            self.last_len = probe.last_reply_len;
            self.last_fingerprint = probe.last_reply_fingerprint;
            self.stable_polls = 0;
            self.stalled_since = None;
        }

        if probe.generating {
            self.stable_polls = 0;
            if is_specific_gemini_chat_url(&probe.url) {
                let since = *self.stalled_since.get_or_insert(now);
                if self.reloads < MAX_STUCK_RELOADS
                    && now.duration_since(since) >= Duration::from_secs(STUCK_GENERATING_RELOAD_SEC)
                {
                    self.reloads += 1;
                    self.stalled_since = None;
                    return (false, true);
                }
            } else {
                self.stalled_since = None;
            }
            return (false, false);
        }

        self.stalled_since = None;
        if self.has_new_reply(probe) {
            if !progressed {
                self.stable_polls = self.stable_polls.saturating_add(1);
            } else {
                self.stable_polls = 0;
            }
            if self.stable_polls >= STABLE_POLLS_REQUIRED {
                return (true, false);
            }
        }
        (false, false)
    }
}

pub fn parse_account_index(cli: Option<u32>, env_val: Option<&str>) -> Option<u32> {
    if cli.is_some() {
        return cli;
    }
    env_val.and_then(|raw| raw.trim().parse::<u32>().ok())
}

pub fn parse_ask_timeout_sec(cli: Option<u64>, env_val: Option<&str>) -> u64 {
    if let Some(secs) = cli {
        return secs.clamp(5, 3600);
    }
    env_val
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(5, 3600))
        .unwrap_or(DEFAULT_ASK_TIMEOUT_SEC)
}

pub fn compose_ask_prompt(
    prompt: &str,
    context_files: &[PathBuf],
) -> Result<String, DelegateError> {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return Err(DelegateError::new(
            DelegateErrorKind::LocalError,
            "prompt must not be empty",
        ));
    }
    let mut out = trimmed.to_owned();
    for path in context_files {
        let bytes = read_file(path, TASK_INPUT_BYTES).map_err(|err| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("failed to read --context-file '{}': {err}", path.display()),
            )
        })?;
        let text = String::from_utf8(bytes).map_err(|err| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!(
                    "--context-file '{}' is not valid UTF-8: {err}",
                    path.display()
                ),
            )
        })?;
        out.push_str("\n\n### Context File: ");
        out.push_str(&path.display().to_string());
        out.push_str("\n```\n");
        out.push_str(&text);
        if !text.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("```");
        check_bytes(out.len(), TASK_INPUT_BYTES, "composed ask prompt")
            .map_err(|err| DelegateError::new(DelegateErrorKind::LocalError, err.to_string()))?;
    }
    check_bytes(out.len(), TASK_INPUT_BYTES, "composed ask prompt")
        .map_err(|err| DelegateError::new(DelegateErrorKind::LocalError, err.to_string()))?;
    Ok(out)
}

pub async fn run_ask(opts: AskOptions) -> i32 {
    if opts.apply {
        let workspace = opts
            .workspace
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        return super::cdp_apply::run_cdp_apply_flow(super::cdp_apply::CdpApplyRequest {
            prompt: opts.prompt,
            constraints: Vec::new(),
            acceptance_criteria: Vec::new(),
            acceptance_commands: opts.acceptance_commands,
            workspace,
            context_files: opts.context_files,
            account: opts.account,
            cdp_port: opts.cdp_port,
            tab_url: opts.tab_url,
            web_model_candidates: opts.web_model_candidates,
            timeout_sec: opts.timeout_sec,
            delete_chat_after: opts.delete_chat_after,
            keep_tab: opts.keep_tab,
            format: opts.format,
            selectors_path: opts.selectors_path,
            report_path: opts.report_path,
        })
        .await;
    }
    match execute_ask(&opts).await {
        Ok(res) => {
            let mut body = json!({
                "ok": true,
                "status": "completed",
                "exit_code": EXIT_COMPLETED,
                "exit_reason": "completed",
                "account": res.account,
                "chat_url": res.chat_url,
                "web_model": res.web_model,
                "elapsed_ms": res.elapsed_ms,
                "chat_deleted": res.chat_deleted,
                "summary": res.reply,
                "reply": res.reply,
            });
            if let Some(saved) =
                super::cdp_apply::persist_fallback_report(opts.report_path.as_deref(), &body)
            {
                body["report_path"] = json!(saved);
            }
            match opts.format {
                OutputFormat::Markdown => println!("{}", res.reply),
                OutputFormat::Json => println!("{body}"),
            }
            EXIT_COMPLETED
        }
        Err(AskFailure::Delegate(err)) => {
            eprintln!("gemlatch ask: {}", err.message);
            if opts.format == OutputFormat::Json {
                println!("{}", emit_error_json(&err));
            }
            err.kind.exit_code()
        }
        Err(AskFailure::TimedOut { message, chat_url }) => {
            eprintln!("gemlatch ask: {message}");
            let mut body = json!({
                "ok": false,
                "status": "timed_out",
                "exit_code": EXIT_TIMED_OUT,
                "exit_reason": "timed_out",
                "reason": "timed_out",
                "error": message,
                "chat_url": chat_url,
            });
            if let Some(saved) =
                super::cdp_apply::persist_fallback_report(opts.report_path.as_deref(), &body)
            {
                body["report_path"] = json!(saved);
            }
            if opts.format == OutputFormat::Json {
                println!("{body}");
            }
            EXIT_TIMED_OUT
        }
    }
}

fn check_probe_blockers(probe: &PageProbe) -> Result<(), DelegateError> {
    if probe.login_redirect {
        return Err(DelegateError::new(
            DelegateErrorKind::LocalError,
            "Gemini Web redirected to login; sign in to this account in the debug browser first",
        ));
    }
    if probe.captcha_required {
        return Err(DelegateError::new(
            DelegateErrorKind::LocalError,
            "Gemini Web requires CAPTCHA or human verification on this account",
        ));
    }
    if probe.rate_limited {
        let mut err = DelegateError::new(
            DelegateErrorKind::RateLimited,
            "Gemini Web rate limit reached on this account",
        );
        err.retry_after_sec = probe.retry_after_sec;
        return Err(err);
    }
    Ok(())
}

fn check_account_match(
    requested_account: Option<u32>,
    observed_url: &str,
) -> Result<(), DelegateError> {
    let Some(expected) = requested_account else {
        return Ok(());
    };
    if let Some(actual) = gemini_url_account_index(observed_url)
        && actual != expected
    {
        return Err(DelegateError::new(
            DelegateErrorKind::LocalError,
            format!(
                "requested --account {expected} (/u/{expected}/), but Gemini Web redirected to /u/{actual}/ ({observed_url}); sign in to that secondary Google account in the debug browser profile first"
            ),
        ));
    }
    Ok(())
}

async fn select_or_open_ask_tab(
    cdp_port: u16,
    targets: &[CdpTarget],
    account: u32,
    tab_url: Option<&str>,
    selectors: &DomSelectors,
    lease_task_id: &str,
    lease_ttl: u64,
) -> Result<(CdpTarget, bool, CdpTargetLease), DelegateError> {
    let pages: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
        .collect();

    if let Some(requested_url) = tab_url {
        let mut matched_any = false;
        for found in pages
            .iter()
            .filter(|t| gemini_tab_urls_match(&t.url, requested_url))
        {
            matched_any = true;
            match CdpTargetLease::try_acquire(cdp_port, &found.id, lease_task_id, None, lease_ttl) {
                Ok(Some(lease)) => return Ok(((*found).clone(), false, lease)),
                Ok(None) => continue,
                Err(err) => {
                    return Err(DelegateError::new(
                        DelegateErrorKind::LocalError,
                        format!("failed to acquire CDP target lease: {err}"),
                    ));
                }
            }
        }
        if matched_any {
            return Err(DelegateError::new(
                DelegateErrorKind::LocalError,
                "target tab matching --tab-url is currently leased by another active worker",
            ));
        }
        return Err(DelegateError::new(
            DelegateErrorKind::LocalError,
            format!("no open Gemini tab matched --tab-url '{requested_url}'"),
        ));
    }

    // Reuse an already-hydrated idle fresh `/u/<account>/app` tab if available.
    for candidate in pages.iter().filter(|t| {
        is_fresh_gemini_app_url(&t.url) && gemini_url_account_index(&t.url) == Some(account)
    }) {
        let Some(ws_url) = candidate.web_socket_debugger_url.as_deref() else {
            continue;
        };
        let lease = match CdpTargetLease::try_acquire(
            cdp_port,
            &candidate.id,
            lease_task_id,
            None,
            lease_ttl,
        ) {
            Ok(Some(lease)) => lease,
            Ok(None) => continue,
            Err(_) => continue,
        };
        if is_unhealthy_landing_title(&candidate.title) {
            let _ = close_tab(cdp_port, &candidate.id, Duration::from_secs(2)).await;
            drop(lease);
            continue;
        }
        let Ok(cdp) = CdpClient::connect(ws_url, Duration::from_secs(2)).await else {
            drop(lease);
            continue;
        };
        let Ok(Ok(probe)) =
            tokio::time::timeout(Duration::from_secs(2), probe_page(&cdp, selectors)).await
        else {
            drop(lease);
            continue;
        };
        let url_ok = probe.url.is_empty()
            || (is_fresh_gemini_app_url(&probe.url)
                && gemini_url_account_index(&probe.url) == Some(account));
        if url_ok
            && probe.input_ready
            && probe.input_empty
            && probe.reply_count == 0
            && !probe.generating
            && !probe.login_redirect
            && !probe.captcha_required
            && !probe.rate_limited
        {
            return Ok(((*candidate).clone(), false, lease));
        }
        drop(lease);
    }

    let app_url = gemini_app_url_for_account(Some(account));
    let tab = open_tab(cdp_port, &app_url, Duration::from_secs(5))
        .await
        .map_err(|err| {
            DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!("failed to open Gemini tab '{app_url}' via CDP: {err}"),
            )
        })?;
    let lease = CdpTargetLease::try_acquire(cdp_port, &tab.id, lease_task_id, None, lease_ttl)
        .map_err(|err| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("failed to lease newly opened Gemini tab: {err}"),
            )
        })?
        .ok_or_else(|| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                "newly opened Gemini tab could not be leased",
            )
        })?;
    Ok((tab, true, lease))
}

pub(super) async fn execute_ask(opts: &AskOptions) -> Result<AskResult, AskFailure> {
    let started = Instant::now();
    let full_prompt =
        compose_ask_prompt(&opts.prompt, &opts.context_files).map_err(AskFailure::Delegate)?;
    let selectors = DomSelectors::load_optional(opts.selectors_path.as_deref())
        .map_err(|err| {
            AskFailure::Delegate(DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("failed to load selectors: {err}"),
            ))
        })?;
    let account = opts
        .tab_url
        .as_deref()
        .and_then(gemini_url_account_index)
        .or(opts.account)
        .unwrap_or(0);
    let lease_task_id = new_managed_id();
    let lease_ttl = opts.timeout_sec.saturating_add(120);

    let targets = list_targets(opts.cdp_port, Duration::from_secs(5))
        .await
        .map_err(|err| {
            AskFailure::Delegate(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!(
                    "failed to connect to Chrome/Brave CDP on 127.0.0.1:{}: {err}",
                    opts.cdp_port
                ),
            ))
        })?;

    // Hold the UI dispatch guard during tab open + readiness + model select + prompt submit
    // so parallel `gemlatch delegate` and `gemlatch ask` workers never fight for focus.
    let ui_guard = CdpUiDispatchGuard::acquire(opts.cdp_port, Duration::from_secs(30))
        .await
        .map_err(|err| {
            AskFailure::Delegate(DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("failed to acquire CDP UI dispatch lock: {err}"),
            ))
        })?;

    let (target, opened_new_tab, _target_lease) = select_or_open_ask_tab(
        opts.cdp_port,
        &targets,
        account,
        opts.tab_url.as_deref(),
        &selectors,
        &lease_task_id,
        lease_ttl,
    )
    .await
    .map_err(AskFailure::Delegate)?;

    let run_result = execute_ask_on_tab(
        opts,
        account,
        &target,
        &selectors,
        &full_prompt,
        ui_guard,
        started,
    )
    .await;

    if opened_new_tab && !opts.keep_tab {
        let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(3)).await;
    }

    run_result
}

async fn execute_ask_on_tab(
    opts: &AskOptions,
    account: u32,
    target: &CdpTarget,
    selectors: &DomSelectors,
    full_prompt: &str,
    ui_guard: CdpUiDispatchGuard,
    started: Instant,
) -> Result<AskResult, AskFailure> {
    let ws_url = target.web_socket_debugger_url.as_deref().ok_or_else(|| {
        AskFailure::Delegate(DelegateError::new(
            DelegateErrorKind::CdpUnavailable,
            "selected Gemini tab has no webSocketDebuggerUrl",
        ))
    })?;
    let cdp = CdpClient::connect(ws_url, Duration::from_secs(5))
        .await
        .map_err(|err| {
            AskFailure::Delegate(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!("failed to connect to Gemini tab via CDP: {err}"),
            ))
        })?;

    // Wait for Gemini Web input box to hydrate.
    let ready_deadline = Instant::now() + Duration::from_secs(READY_WAIT_TIMEOUT_SEC);
    let mut ready_probe = loop {
        match probe_page(&cdp, selectors).await {
            Ok(probe) => {
                check_probe_blockers(&probe).map_err(AskFailure::Delegate)?;
                if probe.input_ready && !probe.generating {
                    break probe;
                }
            }
            Err(err) if Instant::now() >= ready_deadline => {
                return Err(AskFailure::Delegate(classify_dom_error(err)));
            }
            Err(_) => {}
        }
        if Instant::now() >= ready_deadline {
            return Err(AskFailure::Delegate(DelegateError::new(
                DelegateErrorKind::LocalError,
                format!(
                    "Gemini tab for /u/{account}/ did not become ready within {READY_WAIT_TIMEOUT_SEC}s"
                ),
            )));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };

    if opts.tab_url.is_none() {
        check_account_match(opts.account, &ready_probe.url).map_err(AskFailure::Delegate)?;
    }

    if !opts.web_model_candidates.is_empty() {
        let selected = ensure_web_model_candidates(&cdp, selectors, &opts.web_model_candidates)
            .await
            .map_err(|err| AskFailure::Delegate(classify_dom_error(err)))?;
        if !selected.is_empty() {
            ready_probe.web_model = Some(selected);
        }
    }

    let baseline = ReplyBaseline {
        reply_count: ready_probe.reply_count,
        last_reply_len: ready_probe.last_reply_len,
        last_reply_fingerprint: ready_probe.last_reply_fingerprint,
    };

    send_prompt(&cdp, selectors, None, full_prompt)
        .await
        .map_err(|err| AskFailure::Delegate(classify_dom_error(err)))?;

    // Release UI lock right after submission so parallel delegate/ask tabs can stream freely.
    ui_guard.release_after_send(500).await;

    let deadline = Instant::now() + Duration::from_secs(opts.timeout_sec);
    let mut tracker = AskReplyTracker::new(baseline);
    let mut last_chat_url = if is_specific_gemini_chat_url(&ready_probe.url) {
        ready_probe.url.clone()
    } else {
        target.url.clone()
    };
    let mut observed_model = ready_probe.web_model.clone();
    let mut last_probe = ready_probe;

    loop {
        tokio::time::sleep(Duration::from_millis(POLL_INTERVAL_MS)).await;
        if Instant::now() >= deadline {
            return Err(AskFailure::TimedOut {
                message: format!(
                    "timed out after {}s waiting for Gemini reply (url={}, generating={}, reply_count={}, last_reply_len={}, input_empty={})",
                    opts.timeout_sec,
                    last_probe.url,
                    last_probe.generating,
                    last_probe.reply_count,
                    last_probe.last_reply_len,
                    last_probe.input_empty,
                ),
                chat_url: is_specific_gemini_chat_url(&last_chat_url).then_some(last_chat_url),
            });
        }
        let probe = match probe_page(&cdp, selectors).await {
            Ok(p) => p,
            Err(_) => continue,
        };
        check_probe_blockers(&probe).map_err(AskFailure::Delegate)?;
        if is_specific_gemini_chat_url(&probe.url) {
            last_chat_url = probe.url.clone();
        }
        if probe.web_model.is_some() {
            observed_model = probe.web_model.clone();
        }
        last_probe = probe.clone();
        let (settled, should_reload) = tracker.observe(&probe, Instant::now());
        if should_reload {
            eprintln!(
                "gemlatch ask: stream stalled for {STUCK_GENERATING_RELOAD_SEC}s; reloading tab..."
            );
            let _ = cdp.reload().await;
            continue;
        }
        if settled {
            break;
        }
    }

    let reply = read_last_reply(&cdp, selectors)
        .await
        .map_err(|err| AskFailure::Delegate(classify_dom_error(err)))?;

    let mut chat_deleted = false;
    if opts.delete_chat_after
        && let Some(chat_id) = extract_gemini_chat_id(&last_chat_url)
    {
        match delete_gemini_chat_via_cdp(&cdp, &chat_id).await {
            Ok(DeleteChatOutcome::Deleted) => chat_deleted = true,
            Ok(DeleteChatOutcome::NotFoundInSidebar) => {}
            Err(err) => {
                eprintln!("gemlatch ask: warning: failed to delete chat {chat_id}: {err}");
            }
        }
    }

    Ok(AskResult {
        account,
        chat_url: last_chat_url,
        web_model: observed_model,
        elapsed_ms: started.elapsed().as_millis() as u64,
        chat_deleted,
        reply,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_probe() -> PageProbe {
        PageProbe {
            url: "https://gemini.google.com/u/1/app/abc123".into(),
            page_lang: Some("en".into()),
            ready_state: "complete".into(),
            logged_in: true,
            login_redirect: false,
            captcha_required: false,
            rate_limited: false,
            retry_after_sec: None,
            input_ready: true,
            input_empty: true,
            send_enabled: false,
            generating: false,
            approval_card_visible: false,
            reply_count: 0,
            last_reply_len: 0,
            last_reply_fingerprint: 0,
            last_reply_preview: String::new(),
            ui_mode: None,
            web_model: Some("Helium".into()),
            connecting_to_app: None,
        }
    }

    #[test]
    fn account_index_and_app_url_cover_default_and_secondary_accounts() {
        assert_eq!(
            gemini_url_account_index("https://gemini.google.com/app?hl=en"),
            Some(0)
        );
        assert_eq!(
            gemini_url_account_index("https://gemini.google.com/u/0/app"),
            Some(0)
        );
        assert_eq!(
            gemini_url_account_index("https://gemini.google.com/u/1/app/xyz789?hl=en"),
            Some(1)
        );
        assert_eq!(
            gemini_url_account_index("https://gemini.google.com/u/1/usage"),
            Some(1)
        );
        assert_eq!(gemini_url_account_index("https://example.com/u/1/app"), None);

        assert_eq!(
            gemini_app_url_for_account(None),
            "https://gemini.google.com/app?hl=en"
        );
        assert_eq!(
            gemini_app_url_for_account(Some(0)),
            "https://gemini.google.com/app?hl=en"
        );
        assert_eq!(
            gemini_app_url_for_account(Some(1)),
            "https://gemini.google.com/u/1/app?hl=en"
        );
    }

    #[test]
    fn parse_account_index_prefers_cli_over_env() {
        assert_eq!(parse_account_index(Some(2), Some("1")), Some(2));
        assert_eq!(parse_account_index(None, Some(" 1 ")), Some(1));
        assert_eq!(parse_account_index(None, Some("invalid")), None);
        assert_eq!(parse_account_index(None, None), None);
    }

    #[test]
    fn compose_ask_prompt_embeds_context_files_and_rejects_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("sample.rs");
        std::fs::write(&file_path, "fn main() {}\n").unwrap();

        let composed = compose_ask_prompt("Review this", &[file_path.clone()]).unwrap();
        assert!(composed.starts_with("Review this\n\n### Context File: "));
        assert!(composed.contains("fn main() {}\n```"));

        let missing = dir.path().join("nope.rs");
        assert!(compose_ask_prompt("Review this", &[missing]).is_err());
        assert!(compose_ask_prompt("   ", &[]).is_err());
    }

    #[test]
    fn ask_reply_tracker_requires_new_nonempty_stable_reply() {
        let now = Instant::now();
        let mut tracker = AskReplyTracker::new(ReplyBaseline::default());
        let mut probe = sample_probe();

        // Still empty: not settled.
        assert_eq!(tracker.observe(&probe, now), (false, false));

        // Generating: not settled.
        probe.generating = true;
        probe.reply_count = 1;
        probe.last_reply_len = 42;
        probe.last_reply_fingerprint = 111;
        assert_eq!(tracker.observe(&probe, now), (false, false));

        // Generation finished, first poll with final length -> reset stability counter.
        probe.generating = false;
        probe.last_reply_len = 128;
        probe.last_reply_fingerprint = 222;
        assert_eq!(
            tracker.observe(&probe, now + Duration::from_secs(1)),
            (false, false)
        );

        // First and second unchanged polls -> still waiting to avoid mid-stream truncation.
        assert_eq!(
            tracker.observe(&probe, now + Duration::from_secs(2)),
            (false, false)
        );
        assert_eq!(
            tracker.observe(&probe, now + Duration::from_secs(3)),
            (false, false)
        );

        // Third consecutive unchanged poll (3s silence) -> settled!
        assert_eq!(
            tracker.observe(&probe, now + Duration::from_secs(4)),
            (true, false)
        );
    }

    #[test]
    fn ask_reply_tracker_triggers_single_reload_on_stalled_generation() {
        let t0 = Instant::now();
        let mut tracker = AskReplyTracker::new(ReplyBaseline::default());
        let mut probe = sample_probe();
        probe.generating = true;

        assert_eq!(tracker.observe(&probe, t0), (false, false));
        assert_eq!(
            tracker.observe(&probe, t0 + Duration::from_secs(STUCK_GENERATING_RELOAD_SEC)),
            (false, true)
        );
        // Second stall does not exceed MAX_STUCK_RELOADS.
        assert_eq!(
            tracker.observe(
                &probe,
                t0 + Duration::from_secs(STUCK_GENERATING_RELOAD_SEC * 2 + 5)
            ),
            (false, false)
        );
    }

    #[test]
    fn check_account_match_rejects_redirect_to_wrong_account() {
        assert!(check_account_match(None, "https://gemini.google.com/u/0/app?hl=en").is_ok());
        assert!(check_account_match(Some(0), "https://gemini.google.com/app?hl=en").is_ok());
        assert!(check_account_match(Some(1), "https://gemini.google.com/u/1/app?hl=en").is_ok());
        let err = check_account_match(Some(1), "https://gemini.google.com/u/0/app?hl=en")
            .expect_err("must reject redirect from /u/1/ to /u/0/");
        assert!(err.message.contains("requested --account 1"), "{}", err.message);
        assert!(err.message.contains("/u/0/"), "{}", err.message);
    }
}
