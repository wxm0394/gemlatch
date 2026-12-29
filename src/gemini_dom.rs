//! Gemini Web DOM adapter layer, decoupled from raw CDP transport.
//! Supports external TOML selector overrides so UI updates need no recompilation.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cdp::{CdpClient, CdpError};
use crate::delegate::gemini_tab_urls_match;
use crate::task_bus::{ReportStatus, result_delimiters};

#[derive(Debug, Error)]
pub enum DomError {
    #[error("CDP error: {0}")]
    Cdp(#[from] CdpError),
    #[error("failed to load selectors TOML: {0}")]
    Selectors(String),
    #[error("Gemini Web input box not found or not ready")]
    InputNotFound,
    #[error("Gemini Web could not confirm selection of @{0}")]
    MentionNotSelected(String),
    #[error("Gemini Web submission is unconfirmed. Check the conversation before retrying.{0}")]
    SendFailed(String),
    #[error("Gemini Web dispatch blocked: {0}")]
    DispatchBlocked(&'static str),
    #[error("Gemini Web is showing an Allow/Deny approval card.")]
    ApprovalRequired {
        url: String,
        last_reply_preview: String,
    },
    #[error("failed to enforce Gemini Web UI mode '{expected}' (observed: {observed:?})")]
    UiModeMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error("failed to enforce Gemini Web model '{expected}' (observed: {observed:?})")]
    ModelMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error(
        "failed to select any requested Gemini Web model {requested:?} (available: {available:?}, observed: {observed:?})"
    )]
    ModelCandidatesMismatch {
        requested: Vec<String>,
        available: Vec<String>,
        observed: Option<String>,
    },
    #[error(
        "cannot verify requested Gemini Web model {requested:?}: this layout exposes no current-model label or selectable model options (UI mode: {ui_mode:?}). Task mode alone does not prove the model. Open a layout with a model picker or provide --selectors for visible model controls; no prompt was sent."
    )]
    ModelUnverifiable {
        requested: Vec<String>,
        ui_mode: Option<String>,
    },
    #[error("failed to attach files in Gemini Web: {0}")]
    AttachmentFailed(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DomSelectors {
    pub input: Vec<String>,
    pub send_button: Vec<String>,
    pub stop_button: Vec<String>,
    pub assistant_message: Vec<String>,
    pub mention_option: Vec<String>,
    pub mention_chip: Vec<String>,
    pub approval_button: Vec<String>,
    pub mode_button: Vec<String>,
    pub model_picker: Vec<String>,
    pub model_option: Vec<String>,
    pub upload_button: Vec<String>,
    pub upload_menu_item: Vec<String>,
    pub file_input: Vec<String>,
    pub attachment_preview: Vec<String>,
}

impl Default for DomSelectors {
    fn default() -> Self {
        Self {
            input: vec![
                "div.ql-editor[contenteditable=\"true\"]".into(),
                "rich-textarea [contenteditable=\"true\"]".into(),
                "div[role=\"textbox\"][contenteditable=\"true\"]".into(),
            ],
            send_button: vec![
                "button[aria-label*=\"Send\"]".into(),
                "button[aria-label*=\"发送\"]".into(),
                "button[aria-label*=\"提交\"]".into(),
                "button[data-test-id=\"send-button\"]".into(),
                "button.send-button".into(),
            ],
            stop_button: vec![
                "button[aria-label*=\"Stop\"]".into(),
                "button[aria-label*=\"停止\"]".into(),
                "button[data-test-id=\"stop-button\"]".into(),
                "button.stop-button".into(),
            ],
            assistant_message: vec![
                "message-content".into(),
                "[data-test-id=\"message-content\"]".into(),
                ".model-response-text".into(),
                "model-response".into(),
                "[data-test-id*=\"model-response\"]".into(),
            ],
            mention_option: vec![
                ".at-mentions-v2-item".into(),
                ".cdk-overlay-container [role=\"menuitem\"]".into(),
                ".cdk-overlay-container [role=\"option\"]".into(),
                "[role=\"option\"]".into(),
                "[role=\"menuitem\"]".into(),
                "mat-option".into(),
                ".mention-item".into(),
                "gem-menu-item".into(),
            ],
            mention_chip: vec![
                "[data-lexical-editor=\"true\"] strong[data-lexical-text=\"true\"]".into(),
                "[data-at-mention-chip=\"true\"]".into(),
                "[data-chip-raw-text]".into(),
                ".inline-chip-pill".into(),
                ".inline-chip".into(),
                "[contenteditable=\"false\"][data-mention]".into(),
                "[data-mention]".into(),
                "[contenteditable=\"false\"]".into(),
                "[class*=\"mention\"]".into(),
                "[class*=\"chip\"]".into(),
                "[aria-selected=\"true\"]".into(),
            ],
            approval_button: vec![
                "button[aria-label*=\"Allow\"]".into(),
                "button[aria-label*=\"允许\"]".into(),
                "button[data-test-id*=\"allow\"]".into(),
            ],
            mode_button: vec![
                "gem-segmented-button button".into(),
                "button[aria-pressed]".into(),
            ],
            model_picker: vec![
                "button[data-test-id=\"bard-mode-menu-button\"]".into(),
                "button[aria-label*=\"mode picker\"]".into(),
            ],
            model_option: vec![
                "[role=\"menuitemradio\"]".into(),
                "gem-menu-item".into(),
                "[data-test-id^=\"bard-mode-option-\"]".into(),
                "[role=\"menuitem\"]".into(),
            ],
            upload_button: vec![
                "button[aria-label*=\"Upload & tools\"]".into(),
                "button[aria-label*=\"Upload\"]".into(),
                "button[aria-label*=\"Add files\"]".into(),
                "button[aria-label*=\"上传\"]".into(),
                "button[aria-label*=\"添加文件\"]".into(),
                "button[data-test-id=\"open-upload-menu-button\"]".into(),
                "button[data-test-id=\"local-images-files-uploader-button\"]".into(),
            ],
            upload_menu_item: vec![
                ".cdk-overlay-container gem-menu-item".into(),
                ".cdk-overlay-container [role=\"menuitem\"]".into(),
                "button[data-test-id=\"local-images-files-uploader-button\"]".into(),
                "gem-menu-item".into(),
                "[role=\"menuitem\"]".into(),
            ],
            file_input: vec![
                "input[type=\"file\"][name=\"Filedata\"]".into(),
                "images-files-uploader input[type=\"file\"]".into(),
                "input[type=\"file\"].hidden-file-input".into(),
                "input[type=\"file\"]".into(),
            ],
            attachment_preview: vec![
                "uploader-file-preview".into(),
                "[data-test-id*=\"file-preview\"]".into(),
                ".file-preview-chip".into(),
                "file-preview".into(),
                "gem-media-attachment".into(),
            ],
        }
    }
}

impl DomSelectors {
    pub fn load_optional(path: Option<&Path>) -> Result<Self, DomError> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let raw = fs::read_to_string(path)
            .map_err(|e| DomError::Selectors(format!("{}: {e}", path.display())))?;
        toml::from_str(&raw).map_err(|e| DomError::Selectors(e.to_string()))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PageProbe {
    pub url: String,
    #[serde(default)]
    pub page_lang: Option<String>,
    #[serde(default)]
    pub ready_state: String,
    pub logged_in: bool,
    pub login_redirect: bool,
    #[serde(default, alias = "captcha_or_rate_limit")]
    pub captcha_required: bool,
    #[serde(default)]
    pub rate_limited: bool,
    pub retry_after_sec: Option<u64>,
    pub input_ready: bool,
    /// Whether the visible input box currently holds no text. Used to clear leftover drafts
    /// before dispatch without spending an extra CDP round trip.
    #[serde(default)]
    pub input_empty: bool,
    pub send_enabled: bool,
    pub generating: bool,
    #[serde(default)]
    pub connecting_to_app: Option<String>,
    pub approval_card_visible: bool,
    pub reply_count: usize,
    pub last_reply_len: usize,
    #[serde(default)]
    pub last_reply_fingerprint: u32,
    pub last_reply_preview: String,
    #[serde(default)]
    pub ui_mode: Option<String>,
    #[serde(default)]
    pub web_model: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SentinelDone {
    #[serde(default)]
    pub task_id: Option<String>,
    pub status: ReportStatus,
    pub summary: String,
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
}

pub fn parse_sentinel(reply_text: &str) -> Option<SentinelDone> {
    let mut fence: Option<&str> = None;
    let mut last_match = None;
    for line in reply_text.lines() {
        let trimmed = line.trim();
        if let Some(open) = fence {
            if trimmed.starts_with(open) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        if let Some(json_part) = trimmed.strip_prefix("GEMLATCH_DONE:")
            && let Ok(parsed) = serde_json::from_str::<SentinelDone>(json_part.trim())
        {
            last_match = Some(parsed);
        }
    }
    last_match
}

pub(crate) fn extract_nonce_result<'a>(reply: &'a str, nonce: &str) -> Option<&'a str> {
    let (open, close) = result_delimiters(nonce);
    let (before, after_open) = reply.split_once(&open)?;
    let (result, after) = after_open.split_once(&close)?;
    let result = result.trim();
    if result.is_empty()
        || before.contains(&close)
        || result.contains(&open)
        || after.contains(&open)
        || after.contains(&close)
    {
        return None;
    }
    Some(result)
}

const VISIBILITY_HELPER: &str = r#"const isVis = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    const s = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none';
};"#;
const PROBE_HELPERS: &str = include_str!("gemini_probe.js");

fn mention_probe_helpers() -> &'static str {
    PROBE_HELPERS
        .split_once("// === MENTION_HELPERS_START ===")
        .map(|(_, tail)| tail)
        .unwrap_or(PROBE_HELPERS)
}

pub async fn probe_page(cdp: &CdpClient, selectors: &DomSelectors) -> Result<PageProbe, DomError> {
    Ok(probe_page_inner(cdp, selectors, false).await?.0)
}

pub(crate) async fn probe_page_with_reply(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<(PageProbe, String), DomError> {
    probe_page_inner(cdp, selectors, true).await
}

async fn probe_page_inner(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    include_reply: bool,
) -> Result<(PageProbe, String), DomError> {
    let sel_json = serde_json::to_string(selectors).unwrap_or_else(|_| "{}".into());
    let full_reply = if include_reply { "lastText" } else { "null" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {PROBE_HELPERS}
            const sel = {sel_json};
            const firstVis = (list) => {{
                for (const q of list || []) {{
                    for (const n of document.querySelectorAll(q)) {{ if (isVis(n)) return n; }}
                }}
                return null;
            }};
            const url = location.href || '';
            const lowerUrl = url.toLowerCase();
            const loginRedirect = lowerUrl.includes('accounts.google.com') || lowerUrl.includes('servicelogin');
            const hasCaptchaFrame = Array.from(document.querySelectorAll('iframe[src*="recaptcha"],iframe[src*="hcaptcha"],iframe[src*="challenges.cloudflare.com"]')).some(isVis);
            const isSorryUrl = lowerUrl.includes('/sorry/');
            const alertNodes = Array.from(document.querySelectorAll('[role="alert"],[role="dialog"],snack-bar-container,.captcha-container'))
                .filter(n => isVis(n) && !n.closest('model-response,message-content,user-query'));
            const alertText = alertNodes.map(n => (n.innerText || '').toLowerCase()).join(' ');
            const captcha = isSorryUrl || hasCaptchaFrame || /unusual traffic|verify (?:that )?you are human|人机验证/.test(alertText);
            const rateLimited = /too many requests|rate[- ]limit|usage limit|reached (?:your|the) .*limit|limit for .* reached|请求过于频繁|超出.{{0,12}}(?:限额|限制)|达到.{{0,12}}(?:上限|限额)/.test(alertText);
            let retryAfter = 0;
            if (rateLimited) {{
                const timing = alertText.match(/(?:try again in|retry (?:in|after)|wait|请等待|后重试)\s*(.*)/)?.[1] || alertText;
                for (const match of timing.matchAll(/(\d+)\s*(hours?|hrs?|h\b|minutes?|mins?|m\b|seconds?|secs?|s\b|小时|分钟|分|秒)/g)) {{
                    const unit = match[2];
                    retryAfter += Number(match[1]) * (/^h|小时/.test(unit) ? 3600 : /^m|分/.test(unit) ? 60 : 1);
                }}
                if (!retryAfter) {{
                    const clock = timing.match(/\b(\d+):(\d\d)(?::(\d\d))?\b/);
                    if (clock) retryAfter = clock[3]
                        ? Number(clock[1]) * 3600 + Number(clock[2]) * 60 + Number(clock[3])
                        : Number(clock[1]) * 60 + Number(clock[2]);
                }}
            }}
            const input = firstVis(sel.input);
            // Guests get a composer too. The link in Google's header bar can be zero-size.
            const guest = !!document.querySelector('#gb a[href^="https://accounts.google.com/ServiceLogin"]');
            const sendBtn = firstVis(sel.send_button);
            const sendEnabled = !!(sendBtn && !sendBtn.disabled && sendBtn.getAttribute('aria-disabled') !== 'true');
            const stopBtn = firstVis(sel.stop_button);
            const connectingToApp = stopBtn ? detectConnectingApp(document, isVis) : null;
            const approvalVisible = hasVisibleApprovalCard(document, sel.approval_button || [], isVis);
            // When the Chrome window is minimized or hidden, the latest `div.markdown.animate`
            // can keep `height: 0` while its `textContent` already holds the finished reply
            // (`innerText` is empty for zero-height nodes). Fall back to zero-size nodes and
            // `textContent` so read-only nonce tasks still settle in background windows.
            const replies = collectReplyNodes(document, sel.assistant_message);
            const lastText = readReplyText(replies.at(-1));
            const trimmedText = lastText.trim();
            const replyCount = replies.length;
            const modeControls = findModeControls(sel.mode_button, input);
            const activeMode = modeControls.find(control => control.active
                && (control.sameInputRegion || control.sameMain || control.fallbackPair));
            const uiMode = activeMode ? activeMode.mode : null;
            const webModel = currentWebModel(document, sel.model_picker, sel.model_option, isVis);
            return {{
                url,
                page_lang: (() => {{ const l = document.documentElement && document.documentElement.lang ? String(document.documentElement.lang).trim() : ''; return l.length > 0 ? l : null; }})(),
                ready_state: document.readyState || '',
                logged_in: !loginRedirect && !guest && !!input,
                login_redirect: loginRedirect,
                captcha_required: captcha,
                rate_limited: rateLimited,
                retry_after_sec: rateLimited && retryAfter > 0 ? Math.min(86400, retryAfter) : null,
                input_ready: !!input,
                input_empty: !input || (input.innerText || '').trim().length === 0,
                send_enabled: sendEnabled,
                generating: !!stopBtn,
                connecting_to_app: connectingToApp,
                approval_card_visible: approvalVisible,
                reply_count: replyCount,
                last_reply_len: trimmedText.length,
                last_reply_fingerprint: replyFingerprint(lastText),
                last_reply_preview: trimmedText.slice(-240),
                last_reply: {full_reply},
                ui_mode: uiMode,
                web_model: webModel,
            }};
        }})()"#
    );
    let mut val = cdp.eval_json(&script).await?;
    let reply = match val.get_mut("last_reply").map(serde_json::Value::take) {
        Some(serde_json::Value::String(reply)) => reply,
        _ => String::new(),
    };
    let probe = serde_json::from_value(val)
        .map_err(|err| CdpError::Protocol(format!("invalid page probe response: {err}")))?;
    Ok((probe, reply))
}

pub(crate) async fn probe_unblocked_page(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<PageProbe, DomError> {
    let probe = probe_page(cdp, selectors).await?;
    if probe.approval_card_visible {
        return Err(DomError::ApprovalRequired {
            url: probe.url,
            last_reply_preview: probe.last_reply_preview,
        });
    }
    Ok(probe)
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn normalize_tool_name(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '“' | '”' | '「' | '」'));
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_underscore = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if ch == '_' || ch == '-' || ch.is_ascii_whitespace() {
            if !out.is_empty() && !prev_underscore {
                out.push('_');
                prev_underscore = true;
            }
        } else {
            return String::new();
        }
    }
    if out.ends_with('_') {
        out.pop();
    }
    out
}

pub(crate) fn extract_approval_tool_name(card_text: &str) -> Option<String> {
    for line in card_text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "tool:")
            .or_else(|| trimmed.strip_prefix("工具："))
            .or_else(|| trimmed.strip_prefix("工具:"))
        {
            let normalized = normalize_tool_name(rest);
            if !normalized.is_empty() {
                return Some(normalized);
            }
        }
    }
    let lower = card_text.to_ascii_lowercase();
    if let Some(pos) = lower.find("let gemini use ") {
        let after = &card_text[pos + "let gemini use ".len()..];
        if let Some(first_quote) = after.find('"') {
            let rest = &after[first_quote + 1..];
            if let Some(end_quote) = rest.find('"') {
                let normalized = normalize_tool_name(&rest[..end_quote]);
                if !normalized.is_empty() {
                    return Some(normalized);
                }
            }
        }
    }
    None
}

pub(crate) fn extract_approval_task_id(card_text: &str) -> Option<String> {
    for line in card_text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "task_id:") {
            let val = rest
                .trim()
                .trim_matches(|c| matches!(c, '"' | '\'' | '`'));
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
    }
    None
}

pub(crate) fn is_readonly_auto_allow_tool(tool: &str) -> bool {
    matches!(
        tool,
        "get_pending_task"
            | "workspace_snapshot"
            | "code_outline"
            | "code_search"
            | "code_context"
            | "batch_read"
            | "git_diff"
    )
}

pub(crate) async fn try_auto_allow_readonly_card(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_task_id: Option<&str>,
) -> Result<Option<String>, DomError> {
    let sel_json = serde_json::to_string(&selectors.approval_button).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {PROBE_HELPERS}
            return inspectVisibleApprovalCard(document, {sel_json}, isVis);
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    if !val.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Ok(None);
    }
    let card_text = val.get("card_text").and_then(|v| v.as_str()).unwrap_or("");
    let Some(tool) = extract_approval_tool_name(card_text) else {
        return Ok(None);
    };
    if !is_readonly_auto_allow_tool(&tool) {
        return Ok(None);
    }
    if let (Some(expected), Some(actual)) = (expected_task_id, extract_approval_task_id(card_text))
        && actual != expected
    {
        return Ok(None);
    }
    let (Some(x), Some(y)) = (
        val.get("x").and_then(|v| v.as_f64()),
        val.get("y").and_then(|v| v.as_f64()),
    ) else {
        return Ok(None);
    };
    cdp.mouse_click(x, y).await?;
    Ok(Some(tool))
}

pub async fn read_last_reply(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<String, DomError> {
    let sel_json =
        serde_json::to_string(&selectors.assistant_message).unwrap_or_else(|_| "[]".into());
    let reply_helpers = &PROBE_HELPERS[PROBE_HELPERS.find("function readReplyText(").unwrap()
        ..PROBE_HELPERS.find("function modelControlText(").unwrap()];
    let script = format!(
        r#"(() => {{
            {reply_helpers}
            return readReplyText(collectReplyNodes(document, {sel_json}).at(-1));
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(val.as_str().unwrap_or("").to_owned())
}

pub async fn send_prompt(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    mention: Option<&str>,
    text: &str,
) -> Result<(), DomError> {
    submit_once(cdp, selectors, mention, text).await
}

pub(crate) async fn send_follow_up(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    text: &str,
) -> Result<(), DomError> {
    submit_once(cdp, selectors, None, text).await
}

pub(crate) async fn click_stop_and_wait_idle(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_url: &str,
    timeout: Duration,
) -> Result<PageProbe, DomError> {
    let before = probe_unblocked_page(cdp, selectors).await?;
    if !gemini_tab_urls_match(&before.url, expected_url) {
        return Err(DomError::DispatchBlocked("target conversation changed"));
    }
    if !before.generating {
        return Ok(before);
    }
    let stop_sel = serde_json::to_string(&selectors.stop_button).unwrap_or_else(|_| "[]".into());
    let approval_sel =
        serde_json::to_string(&selectors.approval_button).unwrap_or_else(|_| "[]".into());
    let expected_url_json = serde_json::to_string(expected_url).expect("URL can be encoded");
    let approval_helpers =
        &PROBE_HELPERS[..PROBE_HELPERS.find("function replyFingerprint(").unwrap()];
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {approval_helpers}
            const actual = new URL(location.href);
            const expected = new URL({expected_url_json});
            const path = u => u.pathname.replace(/\/+$/, '');
            if (actual.origin !== expected.origin || path(actual) !== path(expected)) return false;
            if (hasVisibleApprovalCard(document, {approval_sel}, isVis)) return false;
            for (const q of {stop_sel}) {{
                for (const stopEl of document.querySelectorAll(q)) {{
                    if (isVis(stopEl) && !stopEl.disabled && stopEl.getAttribute('aria-disabled') !== 'true') {{
                        stopEl.click();
                        return true;
                    }}
                }}
            }}
            return false;
        }})()"#
    );
    let _ = cdp.eval_json(&script).await?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let probe = probe_unblocked_page(cdp, selectors).await?;
        if !gemini_tab_urls_match(&probe.url, expected_url) {
            return Err(DomError::DispatchBlocked("target conversation changed"));
        }
        if !probe.generating && probe.input_ready {
            return Ok(probe);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(DomError::DispatchBlocked(
                "stop button did not settle generation before follow-up",
            ));
        }
    }
}

async fn submit_once(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    mention: Option<&str>,
    text: &str,
) -> Result<(), DomError> {
    let before = prepare_prompt(cdp, selectors, mention, text).await?;
    submit_prepared_prompt(cdp, selectors, &before).await
}

pub(crate) async fn prepare_prompt(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    mention: Option<&str>,
    text: &str,
) -> Result<PageProbe, DomError> {
    let before = probe_unblocked_page(cdp, selectors).await?;
    cdp.bring_to_front().await?;
    focus_input(cdp, selectors).await?;
    // Gemini Web restores unsent input as a draft in new chats, so a leftover mention or prompt
    // from an earlier aborted attempt would be sent in front of the new trigger. Clear the
    // editor before every dispatch, with or without a mention. `input_empty` comes from the
    // probe above, so the common case costs no extra CDP round trip.
    if !before.input_empty {
        clear_input(cdp, selectors).await?;
    }

    if let Some(app_name) = mention.filter(|m| !m.trim().is_empty()) {
        let app_name = app_name.trim().trim_start_matches('@');
        if app_name.is_empty() {
            return Err(DomError::MentionNotSelected(format_mention_failure(
                app_name,
                "invalid_app_name",
                &[],
            )));
        }
        collapse_caret_to_end(cdp, selectors).await?;
        cdp.insert_text("@").await?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        collapse_caret_to_end(cdp, selectors).await?;
        cdp.insert_text(app_name).await?;

        let mut clicked = false;
        let mut auto_chipped = false;
        let mut menu_seen = false;
        let mut last_candidates: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            match find_mention_option(cdp, selectors, app_name, false).await? {
                MentionOptionLookup::MockConfirmed => {
                    clicked = true;
                    break;
                }
                MentionOptionLookup::Found { point, candidates } => {
                    menu_seen = true;
                    if !candidates.is_empty() {
                        last_candidates = candidates;
                    }
                    if let Some((x, y)) = point {
                        cdp.mouse_click(x, y).await?;
                    } else {
                        let _ = find_mention_option(cdp, selectors, app_name, true).await?;
                    }
                    clicked = true;
                    break;
                }
                MentionOptionLookup::NotFound {
                    menu_visible,
                    candidates,
                } => {
                    if menu_visible {
                        menu_seen = true;
                    }
                    if !candidates.is_empty() {
                        last_candidates = candidates;
                    }
                    // Gemini Web can auto-convert an exact @mention into a real inline chip
                    // on cold start or fast insertion without opening the Connectors popup.
                    if !menu_visible && mention_selected(cdp, selectors, app_name).await? {
                        auto_chipped = true;
                        clicked = true;
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        if !clicked {
            let _ = cdp.press_key("Escape", "Escape", 27).await;
            let _ = clear_input(cdp, selectors).await;
            let stage = if menu_seen {
                "option_not_clicked"
            } else {
                "menu_not_found"
            };
            let detail = format_mention_failure(app_name, stage, &last_candidates);
            let message = if stage == "menu_not_found" {
                format!(
                    "{detail}; verify @{app_name} is enabled in Gemini Developer Mode, or activate it once manually and retry with --continue --tab-url"
                )
            } else {
                detail
            };
            return Err(DomError::MentionNotSelected(message));
        }
        let confirm_start = tokio::time::Instant::now();
        let deadline = confirm_start + Duration::from_millis(2500);
        let mut tried_dom_fallback = auto_chipped;
        while !mention_selected(cdp, selectors, app_name).await? {
            if tokio::time::Instant::now() >= deadline {
                let _ = cdp.press_key("Escape", "Escape", 27).await;
                let _ = clear_input(cdp, selectors).await;
                return Err(DomError::MentionNotSelected(format_mention_failure(
                    app_name,
                    "chip_not_confirmed",
                    &last_candidates,
                )));
            }
            if !tried_dom_fallback && confirm_start.elapsed() >= Duration::from_millis(700) {
                tried_dom_fallback = true;
                let _ = find_mention_option(cdp, selectors, app_name, true).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        collapse_caret_to_end(cdp, selectors).await?;
        cdp.insert_text(" ").await?;
    }

    // Insert prompt text in UTF-8-safe chunks via CDP Input.insertText so Quill/Angular updates.
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + 2048).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        cdp.insert_text(&text[start..end]).await?;
        start = end;
    }
    let probe = probe_unblocked_page(cdp, selectors).await?;
    if probe.send_enabled && probe.input_ready && !probe.generating {
        return Ok(probe);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    probe_unblocked_page(cdp, selectors).await
}

fn send_confirm_timeout() -> Duration {
    let secs = std::env::var("GEMLATCH_SEND_CONFIRM_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(3, 60))
        .unwrap_or(20);
    Duration::from_secs(secs)
}

pub(crate) async fn submit_prepared_prompt(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    before: &PageProbe,
) -> Result<(), DomError> {
    let _ = cdp.bring_to_front().await;
    let clicked = click_send_button(cdp, selectors).await?;
    let mut enter_fallback_used = false;
    if !clicked {
        cdp.press_key("Enter", "Enter", 13).await?;
        enter_fallback_used = true;
    }
    // A slow acknowledgement cannot distinguish a lost submission from a delivered turn.
    // Cold `/app?hl=en` tabs over high-latency links can take >10s before clearing the editor
    // or navigating to `/app/<id>`, so wait up to 20s (configurable) and only fall back to
    // focus + Enter after 4s if the send button is still enabled.
    let started = tokio::time::Instant::now();
    let confirm_deadline = started + send_confirm_timeout();
    let mut last_probe: Option<PageProbe> = None;
    while tokio::time::Instant::now() < confirm_deadline {
        let after = probe_unblocked_page(cdp, selectors).await?;
        let url_transitioned = !after.url.is_empty()
            && after.url != before.url
            && crate::delegate::is_specific_gemini_chat_url(&after.url);
        if after.generating
            || after.reply_count > before.reply_count
            || url_transitioned
            || input_is_empty(cdp, selectors).await?
        {
            return Ok(());
        }
        if !enter_fallback_used
            && after.send_enabled
            && started.elapsed() >= Duration::from_millis(4000)
        {
            enter_fallback_used = true;
            let _ = cdp.bring_to_front().await;
            let _ = focus_input(cdp, selectors).await;
            let _ = collapse_caret_to_end(cdp, selectors).await;
            let _ = cdp.press_key("Enter", "Enter", 13).await;
        }
        last_probe = Some(after);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let diag = match last_probe {
        Some(after) => format!(
            " (clicked={clicked}, enter_fallback={enter_fallback_used}, url={}, ready_state={}, input_ready={}, input_empty={}, send_enabled={}, generating={}, replies={}->{})",
            after.url,
            after.ready_state,
            after.input_ready,
            after.input_empty,
            after.send_enabled,
            after.generating,
            before.reply_count,
            after.reply_count
        ),
        None => format!(" (clicked={clicked}, enter_fallback={enter_fallback_used})"),
    };
    Err(DomError::SendFailed(diag))
}

async fn focus_input(cdp: &CdpClient, selectors: &DomSelectors) -> Result<(), DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) {{ el.focus(); el.click(); return true; }}
                }}
            }}
            return false;
        }})()"#
    );
    let ok = cdp.eval_json(&script).await?.as_bool().unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(DomError::InputNotFound)
    }
}

async fn clear_input(cdp: &CdpClient, selectors: &DomSelectors) -> Result<(), DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) {{
                        el.focus();
                        el.click();
                        if (typeof document.execCommand === 'function') {{
                            document.execCommand('selectAll', false, null);
                            document.execCommand('delete', false, null);
                        }}
                        return true;
                    }}
                }}
            }}
            return false;
        }})()"#
    );
    let _ = cdp.eval_json(&script).await?;
    if !input_is_empty(cdp, selectors).await? {
        let select_all_modifiers = if cfg!(target_os = "macos") { 4 } else { 2 };
        let ctrl_a_down = serde_json::json!({
            "type": "rawKeyDown",
            "modifiers": select_all_modifiers,
            "key": "a",
            "code": "KeyA",
            "windowsVirtualKeyCode": 65,
            "nativeVirtualKeyCode": 65,
        });
        let ctrl_a_up = serde_json::json!({
            "type": "keyUp",
            "modifiers": select_all_modifiers,
            "key": "a",
            "code": "KeyA",
            "windowsVirtualKeyCode": 65,
            "nativeVirtualKeyCode": 65,
        });
        let _ = cdp
            .call(
                "Input.dispatchKeyEvent",
                ctrl_a_down,
                Duration::from_secs(3),
            )
            .await;
        let _ = cdp
            .call("Input.dispatchKeyEvent", ctrl_a_up, Duration::from_secs(3))
            .await;
        let _ = cdp.press_key("Backspace", "Backspace", 8).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

async fn collapse_caret_to_end(cdp: &CdpClient, selectors: &DomSelectors) -> Result<(), DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) {{
                        el.focus();
                        const sel = window.getSelection && window.getSelection();
                        if (sel && document.createRange) {{
                            const range = document.createRange();
                            range.selectNodeContents(el);
                            range.collapse(false);
                            sel.removeAllRanges();
                            sel.addRange(range);
                        }}
                        return true;
                    }}
                }}
            }}
            return false;
        }})()"#
    );
    let _ = cdp.eval_json(&script).await?;
    Ok(())
}

enum MentionOptionLookup {
    MockConfirmed,
    Found {
        point: Option<(f64, f64)>,
        candidates: Vec<String>,
    },
    NotFound {
        menu_visible: bool,
        candidates: Vec<String>,
    },
}

fn sanitize_candidate_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !matches!(c, '\u{200B}'..='\u{200D}' | '\u{FEFF}') && !c.is_control())
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(60).collect()
}

fn format_mention_failure(app_name: &str, stage: &str, candidates: &[String]) -> String {
    let sanitized: Vec<String> = candidates
        .iter()
        .map(|c| sanitize_candidate_label(c))
        .filter(|c| !c.is_empty())
        .take(5)
        .collect();
    if sanitized.is_empty() {
        format!("{app_name} (stage={stage})")
    } else {
        format!(
            "{app_name} (stage={stage}, candidates=[{}])",
            sanitized.join(", ")
        )
    }
}

async fn find_mention_option(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    app_name: &str,
    dom_click: bool,
) -> Result<MentionOptionLookup, DomError> {
    let sel_json = serde_json::to_string(&selectors.mention_option).unwrap_or_else(|_| "[]".into());
    let target_json =
        serde_json::to_string(&app_name.to_ascii_lowercase()).unwrap_or_else(|_| "\"\"".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let helpers = mention_probe_helpers();
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {helpers}
            return findMentionOption({sel_json}, {target_json}, {click_flag});
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    if let Some(flag) = val.as_bool() {
        return Ok(if flag {
            MentionOptionLookup::MockConfirmed
        } else {
            MentionOptionLookup::NotFound {
                menu_visible: false,
                candidates: Vec::new(),
            }
        });
    }
    let candidates: Vec<String> = val
        .get("candidates")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(sanitize_candidate_label))
                .filter(|s| !s.is_empty())
                .take(5)
                .collect()
        })
        .unwrap_or_default();
    if val.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Ok(MentionOptionLookup::Found {
            point: extract_point(&val),
            candidates,
        });
    }
    let menu_visible = val
        .get("menuVisible")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(MentionOptionLookup::NotFound {
        menu_visible,
        candidates,
    })
}

async fn mention_selected(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    app_name: &str,
) -> Result<bool, DomError> {
    let inputs = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let chips = serde_json::to_string(&selectors.mention_chip).unwrap_or_else(|_| "[]".into());
    let target = serde_json::to_string(&app_name.to_lowercase()).unwrap_or_else(|_| "\"\"".into());
    let helpers = mention_probe_helpers();
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {helpers}
            const chips={chips};
            return isMentionChipSelected({inputs}, chips, {target});
        }})()"#
    );
    Ok(cdp.eval_json(&script).await?.as_bool().unwrap_or(false))
}

async fn click_send_button(cdp: &CdpClient, selectors: &DomSelectors) -> Result<bool, DomError> {
    let sel_json = serde_json::to_string(&selectors.send_button).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const btn of document.querySelectorAll(q)) {{
                    if (isVis(btn) && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true') {{
                        const rect = typeof btn.getBoundingClientRect === 'function'
                            ? btn.getBoundingClientRect()
                            : null;
                        if (rect && rect.width > 0 && rect.height > 0) {{
                            return {{
                                found: true,
                                x: rect.left + rect.width / 2,
                                y: rect.top + rect.height / 2,
                            }};
                        }}
                        btn.click();
                        return {{ found: true, clicked: true }};
                    }}
                }}
            }}
            return {{ found: false }};
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    if let Some(flag) = val.as_bool() {
        return Ok(flag);
    }
    let Some(found) = val.get("found").and_then(|v| v.as_bool()) else {
        return Err(CdpError::Protocol("invalid send button response".into()).into());
    };
    if !found {
        return Ok(false);
    }
    if let (Some(x), Some(y)) = (
        val.get("x").and_then(|v| v.as_f64()),
        val.get("y").and_then(|v| v.as_f64()),
    ) {
        cdp.mouse_click(x, y).await?;
    }
    Ok(true)
}

async fn input_is_empty(cdp: &CdpClient, selectors: &DomSelectors) -> Result<bool, DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) return (el.innerText || '').trim().length === 0;
                }}
            }}
            return false;
        }})()"#
    );
    cdp.eval_json(&script)
        .await?
        .as_bool()
        .ok_or_else(|| CdpError::Protocol("invalid input confirmation response".into()).into())
}

fn normalized_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .collect()
}

pub fn ui_mode_matches(observed: Option<&str>, expected: &str) -> bool {
    let exp = expected.trim();
    if exp.is_empty() {
        return true;
    }
    observed.is_some_and(|obs| obs.trim().eq_ignore_ascii_case(exp))
}

pub fn web_model_matches(observed: Option<&str>, expected: &str) -> bool {
    let exp_tokens = normalized_tokens(expected);
    if exp_tokens.is_empty() {
        return true;
    }
    let Some(obs) = observed else {
        return false;
    };
    let obs_tokens = normalized_tokens(obs);
    exp_tokens
        .iter()
        .all(|needle| obs_tokens.iter().any(|hay| hay == needle))
}

async fn locate_mode_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_mode: &str,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.mode_button).unwrap_or_else(|_| "[]".into());
    let target_json = serde_json::to_string(&expected_mode.trim().to_ascii_lowercase())
        .unwrap_or_else(|_| "\"\"".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {PROBE_HELPERS}
            const target = {target_json};
            const input = document.querySelector('div[role="textbox"][contenteditable="true"],rich-textarea [contenteditable="true"],div.ql-editor[contenteditable="true"]');
            const candidate = findModeControls({sel_json}, input).find(control => control.mode === target
                && (control.sameInputRegion || control.sameMain || control.fallbackPair));
            if (!candidate) return null;
            const b = candidate.el;
            if (typeof b.scrollIntoView === 'function') b.scrollIntoView({{ block: 'center', inline: 'center' }});
            const r = b.getBoundingClientRect();
            if ({click_flag}) b.click();
            return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn locate_model_picker_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_picker).unwrap_or_else(|_| "[]".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const b of document.querySelectorAll(q)) {{
                    if (!isVis(b)) continue;
                    const r = b.getBoundingClientRect();
                    if ({click_flag}) b.click();
                    return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

const DISABLED_OPTION_HELPER: &str = r#"const isDisabledOption = (el) => {
    if (!el) return true;
    if (el.disabled === true || el.hasAttribute('disabled')) return true;
    if (el.getAttribute('aria-disabled') === 'true') return true;
    if (el.classList && (el.classList.contains('mat-mdc-menu-item-disabled') || el.classList.contains('disabled'))) return true;
    if (el.closest && el.closest('[hidden], [aria-hidden="true"], [inert]')) return true;
    const inner = el.querySelector ? el.querySelector('button, [role="menuitemradio"], [role="menuitem"]') : null;
    if (inner) {
        if (inner.disabled === true || inner.hasAttribute('disabled')) return true;
        if (inner.getAttribute('aria-disabled') === 'true') return true;
        if (inner.classList && (inner.classList.contains('mat-mdc-menu-item-disabled') || inner.classList.contains('disabled'))) return true;
    }
    return false;
};"#;

async fn locate_model_option_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_model: &str,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_option).unwrap_or_else(|_| "[]".into());
    let tokens_json =
        serde_json::to_string(&normalized_tokens(expected_model)).unwrap_or_else(|_| "[]".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {DISABLED_OPTION_HELPER}
            const needles = {tokens_json};
            if (!needles.length) return null;
            const tokenize = (s) => (s || '').toLowerCase().split(/[^\p{{L}}\p{{N}}]+/u).filter(Boolean);
            const visOptions = [];
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el) || isDisabledOption(el)) continue;
                    const st = getComputedStyle(el);
                    if (st.opacity === '0' || st.pointerEvents === 'none') continue;
                    const toks = tokenize(el.innerText || el.getAttribute('aria-label') || '');
                    visOptions.push({{ el, toks }});
                }}
            }}
            const exact = visOptions.find(({{ toks }}) => toks.length === needles.length && needles.every((n, i) => toks[i] === n));
            const matched = exact || visOptions.find(({{ toks }}) => needles.every(n => toks.includes(n)));
            if (matched) {{
                if (typeof matched.el.scrollIntoView === 'function') {{
                    matched.el.scrollIntoView({{ block: 'center', inline: 'center' }});
                }}
                const r = matched.el.getBoundingClientRect();
                if ({click_flag}) matched.el.click();
                return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

fn extract_point(val: &serde_json::Value) -> Option<(f64, f64)> {
    let obj = val.as_object()?;
    let x = obj.get("x")?.as_f64()?;
    let y = obj.get("y")?.as_f64()?;
    let w = obj.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let h = obj.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if w > 0.0 && h > 0.0 {
        Some((x, y))
    } else {
        None
    }
}

pub async fn ensure_ui_mode(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_mode: &str,
) -> Result<String, DomError> {
    let initial = probe_unblocked_page(cdp, selectors).await?;
    if ui_mode_matches(initial.ui_mode.as_deref(), expected_mode) {
        return Ok(initial.ui_mode.unwrap_or_else(|| expected_mode.to_owned()));
    }
    cdp.bring_to_front().await?;
    for attempt in 0..2 {
        let dom_click = attempt == 1;
        if let Some((x, y)) =
            locate_mode_button_point(cdp, selectors, expected_mode, dom_click).await?
            && !dom_click
        {
            cdp.mouse_click(x, y).await?;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1800);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let probe = probe_unblocked_page(cdp, selectors).await?;
            if ui_mode_matches(probe.ui_mode.as_deref(), expected_mode) {
                tokio::time::sleep(Duration::from_millis(250)).await;
                return Ok(probe.ui_mode.unwrap_or_else(|| expected_mode.to_owned()));
            }
        }
    }
    let final_probe = probe_unblocked_page(cdp, selectors).await?;
    Err(DomError::UiModeMismatch {
        expected: expected_mode.to_owned(),
        observed: final_probe.ui_mode,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOptionState {
    pub label: String,
    pub disabled: bool,
}

pub async fn ensure_web_model(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_model: &str,
) -> Result<String, DomError> {
    ensure_web_model_candidates(cdp, selectors, &[expected_model.to_owned()])
        .await
        .map_err(|err| match err {
            DomError::ModelCandidatesMismatch { observed, .. } => DomError::ModelMismatch {
                expected: expected_model.to_owned(),
                observed,
            },
            other => other,
        })
}

pub async fn list_visible_model_option_states(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Vec<ModelOptionState>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_option).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {DISABLED_OPTION_HELPER}
            const out = [];
            const seen = new Set();
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    const label = (el.innerText || el.getAttribute('aria-label') || '').trim().replace(/\s+/g, ' ');
                    if (label && !seen.has(label)) {{
                        seen.add(label);
                        out.push({{ label, disabled: isDisabledOption(el) }});
                    }}
                }}
            }}
            return out;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(val
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    if let Some(s) = v.as_str() {
                        let label = s.trim();
                        (!label.is_empty()).then(|| ModelOptionState {
                            label: label.to_owned(),
                            disabled: false,
                        })
                    } else if let Some(obj) = v.as_object() {
                        let label = obj.get("label")?.as_str()?.trim();
                        if label.is_empty() {
                            return None;
                        }
                        let disabled = obj
                            .get("disabled")
                            .and_then(|d| d.as_bool())
                            .unwrap_or(false);
                        Some(ModelOptionState {
                            label: label.to_owned(),
                            disabled,
                        })
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default())
}

pub async fn list_visible_model_options(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Vec<String>, DomError> {
    Ok(list_visible_model_option_states(cdp, selectors)
        .await?
        .into_iter()
        .map(|opt| opt.label)
        .collect())
}

pub fn pick_matching_candidates<'a>(
    candidates: &'a [String],
    available_options: &[String],
) -> Vec<&'a str> {
    candidates
        .iter()
        .filter_map(|cand| {
            available_options
                .iter()
                .any(|opt| web_model_matches(Some(opt.as_str()), cand))
                .then_some(cand.as_str())
        })
        .collect()
}

pub fn pick_matching_candidate<'a>(
    candidates: &'a [String],
    available_options: &[String],
) -> Option<&'a str> {
    pick_matching_candidates(candidates, available_options)
        .into_iter()
        .next()
}

pub fn pick_selectable_candidates<'a>(
    candidates: &'a [String],
    options: &[ModelOptionState],
) -> Vec<&'a str> {
    let selectable: Vec<String> = options
        .iter()
        .filter(|opt| !opt.disabled)
        .map(|opt| opt.label.clone())
        .collect();
    pick_matching_candidates(candidates, &selectable)
}

async fn open_model_picker_options(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Vec<ModelOptionState>, DomError> {
    let existing = list_visible_model_option_states(cdp, selectors).await?;
    if !existing.is_empty() {
        return Ok(existing);
    }
    for attempt in 0..2 {
        let dom_click = attempt == 1;
        if let Some((px, py)) = locate_model_picker_point(cdp, selectors, dom_click).await?
            && !dom_click
        {
            cdp.mouse_click(px, py).await?;
        }
        let opt_deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
        while tokio::time::Instant::now() < opt_deadline {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let states = list_visible_model_option_states(cdp, selectors).await?;
            if !states.is_empty() {
                return Ok(states);
            }
        }
        let _ = cdp.press_key("Escape", "Escape", 27).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(Vec::new())
}

async fn wait_settled_model_option_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_model: &str,
    deadline: tokio::time::Instant,
) -> Result<Option<(f64, f64)>, DomError> {
    let mut prev: Option<(f64, f64)> = None;
    while tokio::time::Instant::now() < deadline {
        if let Some((x, y)) =
            locate_model_option_point(cdp, selectors, expected_model, false).await?
        {
            if let Some((px, py)) = prev
                && (x - px).abs() <= 2.0
                && (y - py).abs() <= 2.0
            {
                return Ok(Some((x, y)));
            }
            prev = Some((x, y));
            tokio::time::sleep(Duration::from_millis(80)).await;
        } else {
            prev = None;
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }
    Ok(None)
}

pub async fn ensure_web_model_candidates(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    candidates: &[String],
) -> Result<String, DomError> {
    let Some(first) = candidates.first() else {
        return Ok(String::new());
    };
    let initial = probe_unblocked_page(cdp, selectors).await?;
    if web_model_matches(initial.web_model.as_deref(), first) {
        return Ok(initial.web_model.unwrap_or_else(|| first.clone()));
    }
    cdp.bring_to_front().await?;
    let option_states = open_model_picker_options(cdp, selectors).await?;
    let last_available: Vec<String> = option_states.iter().map(|o| o.label.clone()).collect();
    let matching_candidates = pick_selectable_candidates(candidates, &option_states);
    let mut menu_open = !option_states.is_empty();

    for chosen in matching_candidates {
        let current = probe_unblocked_page(cdp, selectors).await?;
        if web_model_matches(current.web_model.as_deref(), chosen) {
            if menu_open {
                let _ = cdp.press_key("Escape", "Escape", 27).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            return Ok(current.web_model.unwrap_or_else(|| chosen.to_owned()));
        }

        for attempt in 0..2 {
            if !menu_open {
                let reopened = open_model_picker_options(cdp, selectors).await?;
                menu_open = !reopened.is_empty();
                if !menu_open {
                    continue;
                }
            }
            let opt_deadline = tokio::time::Instant::now() + Duration::from_millis(2000);
            let point =
                wait_settled_model_option_point(cdp, selectors, chosen, opt_deadline).await?;
            if let Some((ox, oy)) = point {
                cdp.mouse_click(ox, oy).await?;
                let verify_deadline = tokio::time::Instant::now()
                    + Duration::from_millis(if attempt == 0 { 1500 } else { 2000 });
                while tokio::time::Instant::now() < verify_deadline {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let probe = probe_unblocked_page(cdp, selectors).await?;
                    if web_model_matches(probe.web_model.as_deref(), chosen) {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        return Ok(probe.web_model.unwrap_or_else(|| chosen.to_owned()));
                    }
                }
            }
            let _ = cdp.press_key("Escape", "Escape", 27).await;
            menu_open = false;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    if menu_open {
        let _ = cdp.press_key("Escape", "Escape", 27).await;
    }
    let final_probe = probe_unblocked_page(cdp, selectors).await?;
    if !last_available.is_empty()
        && let Some(already) = candidates
            .iter()
            .find(|cand| web_model_matches(final_probe.web_model.as_deref(), cand))
    {
        return Ok(final_probe.web_model.unwrap_or_else(|| already.clone()));
    }
    if final_probe.web_model.is_none() && last_available.is_empty() {
        return Err(DomError::ModelUnverifiable {
            requested: candidates.to_vec(),
            ui_mode: final_probe.ui_mode,
        });
    }
    Err(DomError::ModelCandidatesMismatch {
        requested: candidates.to_vec(),
        available: last_available,
        observed: final_probe.web_model,
    })
}

#[derive(Clone, Debug, Default, Deserialize)]
struct AttachmentStatus {
    #[serde(default)]
    preview_count: usize,
    #[serde(default)]
    loading: bool,
    #[serde(default)]
    images_ready: bool,
    #[serde(default)]
    upload_error: String,
}

fn resolve_attach_timeout_secs() -> u64 {
    std::env::var("GEMLATCH_ATTACH_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30)
        .clamp(1, 120)
}

async fn locate_upload_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.upload_button).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const b of document.querySelectorAll(q)) {{
                    if (!isVis(b)) continue;
                    const r = b.getBoundingClientRect();
                    if (r.width > 10 && r.height > 10) {{
                        return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                    }}
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn locate_upload_menu_item_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json =
        serde_json::to_string(&selectors.upload_menu_item).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const isLocalUpload = (el) => {{
                if ((el.getAttribute('data-test-id') || '') === 'local-images-files-uploader-button') return true;
                const text = ((el.innerText || '') + ' ' + (el.getAttribute('aria-label') || '')).toLowerCase();
                if (text.includes('upload files') || text.includes('upload file') || text.includes('from computer') || text.includes('上传文件') || text.includes('从电脑上传')) {{
                    return true;
                }}
                if (text.includes('上传') && !text.includes('drive') && !text.includes('云端硬盘') && !text.includes('more uploads') && !text.includes('github') && !text.includes('code')) {{
                    return true;
                }}
                return false;
            }};
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    const r = el.getBoundingClientRect();
                    if (r.width <= 20 || r.height <= 20) continue;
                    if (isLocalUpload(el)) {{
                        return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                    }}
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn probe_attachment_status(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<AttachmentStatus, DomError> {
    let preview_json =
        serde_json::to_string(&selectors.attachment_preview).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const previewSelectors = {preview_json};
            const scope = document.querySelector('input-area-v2, .input-area-container') || document;
            let matched = [];
            for (const q of previewSelectors) {{
                const nodes = Array.from(scope.querySelectorAll(q)).filter(isVis);
                if (nodes.length > 0) {{
                    matched = nodes;
                    break;
                }}
            }}
            if (matched.length === 0 && scope !== document) {{
                for (const q of previewSelectors) {{
                    const nodes = Array.from(document.querySelectorAll(q)).filter(isVis);
                    if (nodes.length > 0) {{
                        matched = nodes;
                        break;
                    }}
                }}
            }}
            const spinnerSel = 'mat-spinner, mat-progress-spinner, mat-progress-bar, [role="progressbar"], .loading-spinner';
            let loading = Array.from(scope.querySelectorAll(spinnerSel)).some(isVis);
            if (!loading) {{
                for (const node of matched) {{
                    if (Array.from(node.querySelectorAll(spinnerSel)).some(isVis)) {{
                        loading = true;
                        break;
                    }}
                }}
            }}
            let images_ready = true;
            for (const node of matched) {{
                for (const img of node.querySelectorAll('img')) {{
                    if (!isVis(img)) continue;
                    if (!img.complete || img.naturalWidth <= 0) {{
                        images_ready = false;
                        break;
                    }}
                }}
                if (!images_ready) break;
            }}
            let upload_error = '';
            const quota = Array.from(document.querySelectorAll('freemium-file-upload-quota-exceeded-disclaimer')).find(isVis);
            if (quota) {{
                upload_error = (quota.innerText || 'file upload quota exceeded').trim();
            }} else {{
                const errKeywords = ['failed', 'error', 'unsupported', 'too large', "can't upload", 'cannot upload', 'limit', 'exceeded', '失败', '不支持', '过大', '上限'];
                for (const el of document.querySelectorAll('snack-bar-container, [role="alert"]')) {{
                    if (!isVis(el) || el.closest('model-response, message-content, user-query')) continue;
                    const txt = (el.innerText || '').trim();
                    const lower = txt.toLowerCase();
                    if (errKeywords.some(kw => lower.includes(kw))) {{
                        upload_error = txt;
                        break;
                    }}
                }}
            }}
            return {{
                preview_count: matched.length,
                loading,
                images_ready,
                upload_error,
            }};
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    serde_json::from_value(val)
        .map_err(|e| DomError::AttachmentFailed(format!("invalid attachment status response: {e}")))
}

pub async fn attach_files(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    files: &[PathBuf],
) -> Result<(), DomError> {
    if files.is_empty() {
        return Ok(());
    }
    let mut file_strings = Vec::with_capacity(files.len());
    for p in files {
        let stripped = crate::sandbox::strip_verbatim_prefix(p);
        let s = stripped.to_str().ok_or_else(|| {
            DomError::AttachmentFailed(format!(
                "attachment path is not valid UTF-8: {}",
                stripped.display()
            ))
        })?;
        file_strings.push(s.to_owned());
    }

    probe_unblocked_page(cdp, selectors).await?;
    cdp.bring_to_front().await?;
    let baseline_preview_count = probe_attachment_status(cdp, selectors).await?.preview_count;

    let _ = cdp
        .call("Page.enable", serde_json::json!({}), Duration::from_secs(3))
        .await;
    let _ = cdp
        .call("DOM.enable", serde_json::json!({}), Duration::from_secs(3))
        .await;

    let mut attached = false;
    let mut events_rx = cdp.subscribe_events();
    let _ = cdp.set_intercept_file_chooser_dialog(true).await;

    let primary_res: Result<Option<i64>, DomError> = async {
        let Some((bx, by)) = locate_upload_button_point(cdp, selectors).await? else {
            return Ok(None);
        };
        cdp.click_point(bx, by).await?;
        let mut chooser = cdp
            .wait_for_event(
                &mut events_rx,
                "Page.fileChooserOpened",
                Duration::from_millis(700),
            )
            .await
            .ok();
        if chooser.is_none() {
            let menu_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            let mut clicked_menu = false;
            while tokio::time::Instant::now() < menu_deadline {
                if let Some((mx, my)) = locate_upload_menu_item_point(cdp, selectors).await? {
                    cdp.click_point(mx, my).await?;
                    clicked_menu = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            if clicked_menu {
                chooser = cdp
                    .wait_for_event(
                        &mut events_rx,
                        "Page.fileChooserOpened",
                        Duration::from_secs(5),
                    )
                    .await
                    .ok();
                if chooser.is_none() {
                    let _ = cdp.press_key("Escape", "Escape", 27).await;
                }
            } else {
                let _ = cdp.press_key("Escape", "Escape", 27).await;
            }
        }
        Ok(chooser.and_then(|params| {
            params
                .get("backendNodeId")
                .and_then(serde_json::Value::as_i64)
        }))
    }
    .await;

    let _ = cdp.set_intercept_file_chooser_dialog(false).await;

    if let Some(backend_node_id) = primary_res? {
        cdp.set_file_input_files_by_backend_node(backend_node_id, &file_strings)
            .await
            .map_err(|e| {
                DomError::AttachmentFailed(format!(
                    "DOM.setFileInputFiles (backendNodeId={backend_node_id}) failed: {e}"
                ))
            })?;
        attached = true;
    }

    if !attached {
        for sel in &selectors.file_input {
            if let Some(node_id) = cdp.query_selector_node_id(sel).await? {
                cdp.set_file_input_files_by_node(node_id, &file_strings)
                    .await
                    .map_err(|e| {
                        DomError::AttachmentFailed(format!(
                            "DOM.setFileInputFiles (nodeId={node_id}) failed: {e}"
                        ))
                    })?;
                attached = true;
                break;
            }
        }
    }

    if !attached {
        return Err(DomError::AttachmentFailed(
            "could not locate Gemini Web upload button, file chooser, or file input element".into(),
        ));
    }

    let timeout_secs = resolve_attach_timeout_secs();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let expected_count = baseline_preview_count + files.len();

    loop {
        let status = probe_attachment_status(cdp, selectors).await?;
        if !status.upload_error.is_empty() {
            return Err(DomError::AttachmentFailed(format!(
                "Gemini Web rejected attachment: {}",
                status.upload_error
            )));
        }
        if status.preview_count >= expected_count && !status.loading && status.images_ready {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(DomError::AttachmentFailed(format!(
                "timed out after {timeout_secs}s waiting for {} attachment preview(s) (baseline={baseline_preview_count}, observed_preview_count={}, loading={}, images_ready={})",
                files.len(),
                status.preview_count,
                status.loading,
                status.images_ready
            )));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sentinel_line_from_reply() {
        let reply = "Summary of changes.\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fixed bug\",\"changed_files\":[\"src/lib.rs\"],\"risk_points\":[\"Needs manual smoke check\"]}";
        let parsed = parse_sentinel(reply).unwrap();
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Fixed bug");
        assert_eq!(parsed.changed_files, vec!["src/lib.rs"]);
        assert_eq!(parsed.risk_points, vec!["Needs manual smoke check"]);
    }

    #[test]
    fn parse_sentinel_ignores_fenced_code_blocks() {
        let inside_only = "Example:\n```json\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fake\"}\n```\nDone.";
        assert!(parse_sentinel(inside_only).is_none());

        let tilde_only = "Example:\n~~~\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fake tilde\"}\n~~~\n";
        assert!(parse_sentinel(tilde_only).is_none());

        let real_after_fence = "```text\nGEMLATCH_DONE: {\"status\":\"failed\",\"summary\":\"Fake\"}\n```\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Real\",\"risk_points\":[\"r1\"]}";
        let parsed = parse_sentinel(real_after_fence).unwrap();
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Real");
        assert_eq!(parsed.risk_points, vec!["r1"]);
    }

    #[test]
    fn nonce_result_requires_an_exact_ordered_pair_and_nonempty_content() {
        let nonce = "9ca1047b3875d62e";
        let (open, close) = result_delimiters(nonce);
        let reply = format!("Start\n{open}\n# Findings\nsrc/lib.rs:12\n{close}\nEnd");
        assert_eq!(
            extract_nonce_result(&reply, nonce),
            Some("# Findings\nsrc/lib.rs:12")
        );
        for invalid in [
            format!("{close} findings {open}"),
            format!("{open} findings"),
            format!("{open} \n {close}"),
            format!("{open} {open} findings {close}"),
            format!("{close} {open} findings {close}"),
            format!("{open} findings {close} {close}"),
            format!("{open} findings {close} {open}"),
            reply.replace("9ca1047b3875d62e", "9ca1047b3875d62f"),
        ] {
            assert_eq!(extract_nonce_result(&invalid, nonce), None, "{invalid}");
        }
    }

    #[test]
    fn matches_ui_mode_and_web_model_tokens_strictly() {
        assert!(ui_mode_matches(Some("task"), "Task"));
        assert!(!ui_mode_matches(Some("chat"), "Task"));
        assert!(!ui_mode_matches(None, "task"));

        assert!(web_model_matches(Some("Hydrogen"), "Hydrogen"));
        assert!(web_model_matches(
            Some("Everyday help 4 Hydrogen"),
            "hydrogen"
        ));
        assert!(web_model_matches(Some("4 Hydrogen"), "4 hydrogen"));
        assert!(web_model_matches(Some("深度思考 · Pro"), "深度思考"));
        assert!(!web_model_matches(Some("Neon"), "Hydrogen"));
        assert!(!web_model_matches(Some("Neon Medium"), "Hydrogen"));
        assert!(!web_model_matches(None, "Hydrogen"));
    }

    #[test]
    fn picks_highest_priority_matching_candidate_model() {
        let candidates = vec!["Hydrogen".into(), "Pro".into(), "Thinking".into()];
        let available1 = vec!["Flash".into(), "Pro".into(), "Hydrogen".into()];
        assert_eq!(
            pick_matching_candidate(&candidates, &available1),
            Some("Hydrogen")
        );

        let available2 = vec!["Flash".into(), "Thinking".into(), "Pro".into()];
        assert_eq!(
            pick_matching_candidate(&candidates, &available2),
            Some("Pro")
        );

        let available3 = vec!["Flash".into(), "Neon".into()];
        assert_eq!(pick_matching_candidate(&candidates, &available3), None);
    }

    #[test]
    fn selectors_toml_supports_attachment_fields_and_legacy_files() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.toml");
        fs::write(&legacy, "input = ['div.custom-input']\n").unwrap();
        let parsed_legacy = DomSelectors::load_optional(Some(&legacy)).unwrap();
        assert_eq!(parsed_legacy.input, vec!["div.custom-input"]);
        assert!(!parsed_legacy.upload_button.is_empty());
        assert!(!parsed_legacy.upload_menu_item.is_empty());
        assert!(!parsed_legacy.file_input.is_empty());
        assert!(!parsed_legacy.attachment_preview.is_empty());

        let custom = dir.path().join("custom.toml");
        fs::write(
            &custom,
            r#"
upload_button = ["button.my-upload"]
upload_menu_item = [".my-menu-item"]
file_input = ["input.my-file"]
attachment_preview = [".my-preview"]
"#,
        )
        .unwrap();
        let parsed_custom = DomSelectors::load_optional(Some(&custom)).unwrap();
        assert_eq!(parsed_custom.upload_button, vec!["button.my-upload"]);
        assert_eq!(parsed_custom.upload_menu_item, vec![".my-menu-item"]);
        assert_eq!(parsed_custom.file_input, vec!["input.my-file"]);
        assert_eq!(parsed_custom.attachment_preview, vec![".my-preview"]);
    }

    #[test]
    fn assistant_message_prefers_message_content_and_sentinel_ignores_trailing_chrome() {
        let selectors = DomSelectors::default();
        let mc_idx = selectors
            .assistant_message
            .iter()
            .position(|s| s == "message-content")
            .expect("message-content selector present");
        let mr_idx = selectors
            .assistant_message
            .iter()
            .position(|s| s == "model-response")
            .expect("model-response selector present");
        assert!(mc_idx < mr_idx);

        let reply = "Summary\nGEMLATCH_DONE: {\"task_id\":\"t_123\",\"status\":\"completed\",\"summary\":\"Recon ok\"}\n<<>>\nComplete";
        let parsed = parse_sentinel(reply).expect("sentinel parsed despite trailing chrome");
        assert_eq!(parsed.task_id.as_deref(), Some("t_123"));
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Recon ok");
    }

    #[test]
    fn pick_selectable_candidates_skips_disabled_and_falls_back() {
        let candidates = vec!["Carbon".into(), "Neon".into(), "Hydrogen".into()];
        let options = vec![
            ModelOptionState {
                label: "Code & complex work 4 Carbon".into(),
                disabled: true,
            },
            ModelOptionState {
                label: "Neon".into(),
                disabled: false,
            },
            ModelOptionState {
                label: "Hydrogen".into(),
                disabled: false,
            },
        ];
        assert_eq!(
            pick_selectable_candidates(&candidates, &options),
            vec!["Neon", "Hydrogen"]
        );
    }

    #[test]
    fn selectors_toml_supports_mention_chip_defaults_legacy_and_custom() {
        let defaults = DomSelectors::default();
        assert!(
            defaults
                .mention_option
                .iter()
                .any(|s| s == ".at-mentions-v2-item")
        );
        assert!(
            defaults
                .mention_option
                .iter()
                .any(|s| s == ".cdk-overlay-container [role=\"menuitem\"]")
        );
        assert!(
            defaults
                .mention_chip
                .iter()
                .any(|s| s == "[data-at-mention-chip=\"true\"]")
        );
        assert!(
            defaults
                .mention_chip
                .iter()
                .any(|s| s == "[data-chip-raw-text]")
        );
        assert!(
            defaults
                .mention_chip
                .iter()
                .any(|s| s == ".inline-chip-pill")
        );

        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/gemini-mention-v2.json")).unwrap();
        assert_eq!(
            fixture["mentionChipSelectors"],
            serde_json::json!(defaults.mention_chip)
        );

        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy_mention.toml");
        fs::write(&legacy, "mention_option = ['.legacy-opt']\n").unwrap();
        let parsed_legacy = DomSelectors::load_optional(Some(&legacy)).unwrap();
        assert_eq!(parsed_legacy.mention_option, vec![".legacy-opt"]);
        assert_eq!(parsed_legacy.mention_chip, defaults.mention_chip);

        let custom = dir.path().join("custom_mention.toml");
        fs::write(
            &custom,
            "mention_chip = ['[data-custom-chip]', '.custom-pill']\n",
        )
        .unwrap();
        let parsed_custom = DomSelectors::load_optional(Some(&custom)).unwrap();
        assert_eq!(
            parsed_custom.mention_chip,
            vec!["[data-custom-chip]", ".custom-pill"]
        );
    }

    #[test]
    fn mention_failure_diagnostic_preserves_prefix_and_sanitizes_candidates() {
        let long_label = format!("  \u{FEFF}Connector\t\n{}\u{0007}  ", "X".repeat(80));
        let candidates = vec![
            "MY".into(),
            long_label,
            "Drive".into(),
            "Gmail".into(),
            "Calendar".into(),
            "IgnoredSixth".into(),
        ];
        let err = DomError::MentionNotSelected(format_mention_failure(
            "Gemlatch",
            "option_not_clicked",
            &candidates,
        ));
        let msg = err.to_string();
        assert!(
            msg.starts_with("Gemini Web could not confirm selection of @Gemlatch"),
            "{msg}"
        );
        assert!(msg.contains("stage=option_not_clicked"), "{msg}");
        assert!(msg.contains("MY"), "{msg}");
        assert!(msg.contains("Calendar"), "{msg}");
        assert!(!msg.contains("IgnoredSixth"), "{msg}");
        assert!(!msg.contains('\u{FEFF}'), "{msg}");
        assert!(!msg.contains('\u{0007}'), "{msg}");
        let second = sanitize_candidate_label(&candidates[1]);
        assert_eq!(second.chars().count(), 60);

        let empty_err =
            DomError::MentionNotSelected(format_mention_failure("MY", "menu_not_found", &[]));
        assert_eq!(
            empty_err.to_string(),
            "Gemini Web could not confirm selection of @MY (stage=menu_not_found)"
        );
    }

    #[test]
    fn approval_card_readonly_tool_extraction_and_allowlist() {
        let readonly_card = "Gemlatch\n\nLet Gemini use \"code search\" from Gemlatch\n\nTool: code search\n\nsubpath: src\ntask_id: task_20261221_041440_dd6912\nDeny\nAllow";
        let tool = extract_approval_tool_name(readonly_card).expect("tool extracted");
        assert_eq!(tool, "code_search");
        assert!(is_readonly_auto_allow_tool(&tool));
        assert_eq!(
            extract_approval_task_id(readonly_card).as_deref(),
            Some("task_20261221_041440_dd6912")
        );

        let fallback_card = "Gemlatch\nLet Gemini use \"Batch Read\" from Gemlatch\nDeny\nAllow";
        assert_eq!(
            extract_approval_tool_name(fallback_card).as_deref(),
            Some("batch_read")
        );
        assert!(is_readonly_auto_allow_tool("batch_read"));
        assert!(is_readonly_auto_allow_tool("get_pending_task"));
        assert!(is_readonly_auto_allow_tool("workspace_snapshot"));
        assert!(is_readonly_auto_allow_tool("code_outline"));
        assert!(is_readonly_auto_allow_tool("code_context"));
        assert!(is_readonly_auto_allow_tool("git_diff"));

        for blocked in [
            "Tool: scoped exec",
            "Tool: safe patch",
            "Tool: shell_exec",
            "Tool: rollback_last",
            "Tool: report_task_done",
            "Tool: batch_submit",
        ] {
            let parsed = extract_approval_tool_name(blocked).expect("parsed");
            assert!(!is_readonly_auto_allow_tool(&parsed), "must not allow {parsed}");
        }

        assert_eq!(extract_approval_tool_name("Deny\nAllow"), None);
        assert_eq!(extract_approval_tool_name("Tool: code search; rm -rf /"), None);
    }
}
