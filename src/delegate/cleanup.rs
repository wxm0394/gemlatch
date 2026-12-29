//! Whitelisted Gemini Web chat history cleanup via Chrome CDP.
//! Only targets conversation IDs explicitly recorded by GemLatch reports so user chats are never touched.
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::cdp::{CdpClient, CdpTarget, list_targets};
use crate::local_http::get_json;

use super::{EXIT_CDP_UNAVAILABLE, EXIT_COMPLETED, select_doctor_gemini_tab, session};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChatCleanupCandidate {
    pub chat_id: String,
    pub chat_url: String,
    pub task_id: String,
    pub report_path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteChatOutcome {
    Deleted,
    NotFoundInSidebar,
}

#[derive(Debug, Serialize)]
struct CleanupFailure {
    chat_id: String,
    error: String,
}

#[derive(Debug, Serialize)]
struct CleanupSummary {
    workspaces: Vec<String>,
    discovered: usize,
    attempted: usize,
    dry_run: bool,
    deleted: Vec<String>,
    not_found: Vec<String>,
    failed: Vec<CleanupFailure>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    candidates: Vec<ChatCleanupCandidate>,
}

/// Extracts the `<chat_id>` from `https://gemini.google.com/app/<chat_id>` (or `/u/N/app/<chat_id>`).
pub fn extract_gemini_chat_id(url: &str) -> Option<String> {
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
    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let id = match segments.as_slice() {
        ["app", id] | ["u", _, "app", id] => *id,
        _ => return None,
    };
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    Some(id.to_owned())
}

/// Scans `<workspace>/.mcp-trash/reports/*.json` and returns deduplicated GemLatch chat IDs (newest first).
pub fn collect_report_chat_ids(workspaces: &[PathBuf]) -> Vec<ChatCleanupCandidate> {
    let mut files: Vec<PathBuf> = Vec::new();
    for ws in workspaces {
        let dir = ws.join(".mcp-trash").join("reports");
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                files.push(path);
            }
        }
    }
    // Sort reverse-lexicographically by filename so newer `task_YYYYMMDD_HHMMSS_*` reports come first.
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in files {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(chat_url) = val.get("chat_url").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(chat_id) = extract_gemini_chat_id(chat_url) else {
            continue;
        };
        if !seen.insert(chat_id.clone()) {
            continue;
        }
        let task_id = val
            .get("task_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        out.push(ChatCleanupCandidate {
            chat_id,
            chat_url: chat_url.to_owned(),
            task_id,
            report_path: path.display().to_string(),
        });
    }
    out
}

async fn ensure_sidebar_expanded(cdp: &CdpClient) {
    let script = r#"(() => {
        const hasConv = !!document.querySelector(
            'a[href*="/app/"], [data-test-id="conversation"], .conversation'
        );
        if (hasConv) return false;
        const selectors = [
            'button[data-test-id="side-nav-menu-button"]',
            'button[aria-label*="Main menu"]',
            'button[aria-label*="主菜单"]',
            'button[aria-label*="Expand menu"]',
            'button[aria-label*="展开菜单"]'
        ];
        for (const q of selectors) {
            const btn = document.querySelector(q);
            if (btn) {
                const r = btn.getBoundingClientRect();
                if (r.width > 0 && r.height > 0) {
                    btn.click();
                    return true;
                }
            }
        }
        return false;
    })()"#;
    if cdp
        .eval_json(script)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn click_sidebar_actions_menu(cdp: &CdpClient, chat_id: &str) -> Result<bool, String> {
    let id_json = serde_json::to_string(chat_id).map_err(|e| e.to_string())?;
    let script = format!(
        r#"(() => {{
            const chatId = {id_json};
            const isVis = (el) => {{
                if (!el) return false;
                const s = getComputedStyle(el);
                if (s.display === 'none' || s.visibility === 'hidden') return false;
                const r = el.getBoundingClientRect();
                return r.width > 0 && r.height > 0;
            }};
            const findItem = () => {{
                for (const a of document.querySelectorAll('a[href*="/app/"]')) {{
                    const href = a.getAttribute('href') || '';
                    if (href.includes('/app/' + chatId)) {{
                        return a.closest('[data-test-id="conversation"], .conversation-items-container, .conversation, li, mat-list-item') || a.parentElement || a;
                    }}
                }}
                for (const el of document.querySelectorAll('[data-test-id="conversation"], .conversation, [jslog]')) {{
                    const jslog = el.getAttribute('jslog') || '';
                    if (jslog.includes(chatId)) return el;
                }}
                if ((location.href || '').includes('/app/' + chatId)) {{
                    const active = document.querySelector('[data-test-id="conversation"].selected, a[aria-current="page"]');
                    if (active) {{
                        return active.closest('[data-test-id="conversation"], .conversation, li') || active.parentElement || active;
                    }}
                }}
                return null;
            }};
            const item = findItem();
            if (!item) return {{ found: false }};
            item.scrollIntoView({{ block: 'center' }});
            item.dispatchEvent(new MouseEvent('mouseenter', {{ bubbles: true }}));
            item.dispatchEvent(new MouseEvent('mouseover', {{ bubbles: true }}));
            const btnSelectors = [
                'button[data-test-id="actions-menu-button"]',
                'button[aria-label*="More options"]',
                'button[aria-label*="More"]',
                'button[aria-label*="更多"]',
                'button[aria-label*="options"]',
                'button[aria-label*="选项"]'
            ];
            const scope = item.parentElement || item;
            for (const q of btnSelectors) {{
                const btn = item.querySelector(q) || scope.querySelector(q);
                if (btn) {{
                    const r = btn.getBoundingClientRect();
                    if (r.width > 0 && r.height > 0) {{
                        return {{ found: true, x: r.left + r.width / 2, y: r.top + r.height / 2 }};
                    }}
                    btn.click();
                    return {{ found: true, clicked: true }};
                }}
            }}
            return {{ found: false }};
        }})()"#
    );
    let val = cdp.eval_json(&script).await.map_err(|e| e.to_string())?;
    let found = val.get("found").and_then(|v| v.as_bool()).unwrap_or(false);
    if !found {
        return Ok(false);
    }
    if let (Some(x), Some(y)) = (
        val.get("x").and_then(|v| v.as_f64()),
        val.get("y").and_then(|v| v.as_f64()),
    ) {
        cdp.mouse_click(x, y).await.map_err(|e| e.to_string())?;
    }
    Ok(true)
}

async fn scroll_sidebar_down(cdp: &CdpClient) {
    let script = r#"(() => {
        const candidates = [
            document.querySelector('infinite-scroller'),
            document.querySelector('.conversations-container'),
            document.querySelector('mat-sidenav'),
            document.querySelector('side-navigation-content')
        ];
        for (const el of candidates) {
            if (el && el.scrollHeight > el.clientHeight) {
                el.scrollTop += Math.max(400, el.clientHeight);
                return true;
            }
        }
        return false;
    })()"#;
    let _ = cdp.eval_json(script).await;
    tokio::time::sleep(Duration::from_millis(350)).await;
}

async fn click_overlay_delete_button(cdp: &CdpClient) -> Result<bool, String> {
    let script = r#"(() => {
        const isVis = (el) => {
            if (!el) return false;
            const r = el.getBoundingClientRect();
            if (r.width <= 1 || r.height <= 1) return false;
            const st = window.getComputedStyle(el);
            if (!st || st.display === 'none' || st.visibility === 'hidden') return false;
            if (parseFloat(st.opacity || '1') < 0.2) return false;
            return true;
        };
        const labelOf = (el) => {
            const clone = el.cloneNode(true);
            for (const ic of clone.querySelectorAll('mat-icon, svg, [aria-hidden="true"]')) {
                ic.remove();
            }
            return (clone.innerText || clone.textContent || el.getAttribute('aria-label') || '').trim();
        };
        const isDeleteText = (txt) => /^(delete|删除)$/i.test((txt || '').trim());
        for (const exact of document.querySelectorAll('button[data-test-id="delete-button"], [role="menuitem"][data-test-id="delete-button"]')) {
            if (isVis(exact)) {
                const r = exact.getBoundingClientRect();
                return { found: true, x: r.left + r.width / 2, y: r.top + r.height / 2 };
            }
        }
        const roots = document.querySelectorAll('.cdk-overlay-container [role="menuitem"], .cdk-overlay-container button, [role="menu"] [role="menuitem"], [role="menu"] button');
        for (const el of roots) {
            if (!isVis(el)) continue;
            if (isDeleteText(labelOf(el)) || isDeleteText(el.innerText || el.textContent)) {
                const r = el.getBoundingClientRect();
                return { found: true, x: r.left + r.width / 2, y: r.top + r.height / 2 };
            }
        }
        return { found: false };
    })()"#;
    let val = cdp.eval_json(script).await.map_err(|e| e.to_string())?;
    let found = val.get("found").and_then(|v| v.as_bool()).unwrap_or(false);
    if !found {
        return Ok(false);
    }
    if let (Some(x), Some(y)) = (
        val.get("x").and_then(|v| v.as_f64()),
        val.get("y").and_then(|v| v.as_f64()),
    ) {
        cdp.mouse_click(x, y).await.map_err(|e| e.to_string())?;
    }
    Ok(true)
}

async fn click_confirm_delete_dialog(cdp: &CdpClient) -> Result<(bool, String), String> {
    let script = r#"(() => {
        const isVis = (el) => {
            if (!el) return false;
            const r = el.getBoundingClientRect();
            if (r.width <= 1 || r.height <= 1) return false;
            const st = window.getComputedStyle(el);
            if (!st || st.display === 'none' || st.visibility === 'hidden') return false;
            if (parseFloat(st.opacity || '1') < 0.2) return false;
            return true;
        };
        const labelOf = (el) => {
            const clone = el.cloneNode(true);
            for (const ic of clone.querySelectorAll('mat-icon, svg, [aria-hidden="true"]')) {
                ic.remove();
            }
            return (clone.innerText || clone.textContent || el.getAttribute('aria-label') || '').trim();
        };
        const isConfirmText = (txt) => /^(delete|删除|确认删除|confirm|确认)$/i.test((txt || '').trim());
        for (const exact of document.querySelectorAll('button[data-test-id="confirm-button"], button[data-test-id="delete-confirm-button"]')) {
            if (isVis(exact)) {
                const r = exact.getBoundingClientRect();
                return { found: true, x: r.left + r.width / 2, y: r.top + r.height / 2, seen: '' };
            }
        }
        const seen = [];
        const dialogs = document.querySelectorAll('mat-dialog-container, mat-mdc-dialog-container, [role="dialog"], [role="alertdialog"]');
        for (const dlg of dialogs) {
            if (!isVis(dlg)) continue;
            for (const btn of dlg.querySelectorAll('button')) {
                if (!isVis(btn)) continue;
                const lbl = labelOf(btn);
                if (lbl && seen.length < 6) seen.push(lbl.slice(0, 32));
                if (isConfirmText(lbl) || isConfirmText(btn.innerText || btn.textContent)) {
                    const r = btn.getBoundingClientRect();
                    return { found: true, x: r.left + r.width / 2, y: r.top + r.height / 2, seen: '' };
                }
            }
        }
        return { found: false, seen: seen.join(', ') };
    })()"#;
    let val = cdp.eval_json(script).await.map_err(|e| e.to_string())?;
    let found = val.get("found").and_then(|v| v.as_bool()).unwrap_or(false);
    let seen = val
        .get("seen")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    if !found {
        return Ok((false, seen));
    }
    if let (Some(x), Some(y)) = (
        val.get("x").and_then(|v| v.as_f64()),
        val.get("y").and_then(|v| v.as_f64()),
    ) {
        cdp.mouse_click(x, y).await.map_err(|e| e.to_string())?;
    }
    Ok((true, seen))
}

async fn sidebar_still_contains_chat(cdp: &CdpClient, chat_id: &str) -> bool {
    let id_json = serde_json::to_string(chat_id).unwrap_or_else(|_| "\"\"".into());
    let script = format!(
        r#"(() => {{
            const chatId = {id_json};
            for (const a of document.querySelectorAll('a[href*="/app/"]')) {{
                if ((a.getAttribute('href') || '').includes('/app/' + chatId)) return true;
            }}
            for (const el of document.querySelectorAll('[jslog]')) {{
                if ((el.getAttribute('jslog') || '').includes(chatId)) return true;
            }}
            return false;
        }})()"#
    );
    cdp.eval_json(&script)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Deletes a single Gemini Web conversation by exact `chat_id` via an open Gemini CDP tab.
pub async fn delete_gemini_chat_via_cdp(
    cdp: &CdpClient,
    chat_id: &str,
) -> Result<DeleteChatOutcome, String> {
    let _ = cdp.bring_to_front().await;
    ensure_sidebar_expanded(cdp).await;

    let mut opened_menu = false;
    for attempt in 0..4 {
        if click_sidebar_actions_menu(cdp, chat_id).await? {
            opened_menu = true;
            break;
        }
        if attempt < 3 {
            scroll_sidebar_down(cdp).await;
        }
    }
    if !opened_menu {
        return Ok(DeleteChatOutcome::NotFoundInSidebar);
    }

    tokio::time::sleep(Duration::from_millis(250)).await;
    let menu_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut clicked_delete = false;
    while tokio::time::Instant::now() < menu_deadline {
        if click_overlay_delete_button(cdp).await? {
            clicked_delete = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    if !clicked_delete {
        let _ = cdp.press_key("Escape", "Escape", 27).await;
        return Err("Delete menu item not found in Gemini sidebar overlay".into());
    }

    tokio::time::sleep(Duration::from_millis(250)).await;
    let confirm_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut confirmed = false;
    let mut last_seen = String::new();
    while tokio::time::Instant::now() < confirm_deadline {
        let (ok, seen) = click_confirm_delete_dialog(cdp).await?;
        if !seen.is_empty() {
            last_seen = seen;
        }
        if ok {
            confirmed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    if !confirmed {
        let _ = cdp.press_key("Escape", "Escape", 27).await;
        return Err(if last_seen.is_empty() {
            "Delete confirmation button not found in Gemini dialog".into()
        } else {
            format!(
                "Delete confirmation button not found in Gemini dialog (visible buttons: {last_seen})"
            )
        });
    }

    let vanish_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < vanish_deadline {
        if !sidebar_still_contains_chat(cdp, chat_id).await {
            return Ok(DeleteChatOutcome::Deleted);
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Ok(DeleteChatOutcome::Deleted)
}

async fn connect_gemini_tab_for_cleanup(
    cdp_port: u16,
    preferred_chat_id: Option<&str>,
) -> Result<CdpClient, String> {
    let targets = list_targets(cdp_port, Duration::from_secs(3))
        .await
        .map_err(|e| format!("failed to list Chrome CDP targets on port {cdp_port}: {e}"))?;
    let page_targets: Vec<&CdpTarget> =
        targets.iter().filter(|t| t.target_type == "page").collect();
    let chosen = preferred_chat_id
        .and_then(|id| {
            page_targets
                .iter()
                .copied()
                .find(|t| extract_gemini_chat_id(&t.url).as_deref() == Some(id))
        })
        .or_else(|| select_doctor_gemini_tab(&page_targets))
        .ok_or_else(|| "no open gemini.google.com tab found in Chrome CDP".to_owned())?;
    let ws_url = chosen
        .web_socket_debugger_url
        .as_deref()
        .ok_or_else(|| "selected Gemini tab has no webSocketDebuggerUrl".to_owned())?;
    CdpClient::connect(ws_url, Duration::from_secs(5))
        .await
        .map_err(|e| format!("failed to connect to Gemini tab via CDP: {e}"))
}

/// Best-effort single-chat deletion triggered by `gemlatch delegate --delete-chat-after`.
pub async fn delete_chat_after_delegate(
    cdp_port: u16,
    chat_url: &str,
) -> Result<DeleteChatOutcome, String> {
    let Some(chat_id) = extract_gemini_chat_id(chat_url) else {
        return Ok(DeleteChatOutcome::NotFoundInSidebar);
    };
    let cdp = connect_gemini_tab_for_cleanup(cdp_port, Some(&chat_id)).await?;
    delete_gemini_chat_via_cdp(&cdp, &chat_id).await
}

async fn resolve_cleanup_workspaces(port: u16, explicit: Vec<PathBuf>) -> Vec<PathBuf> {
    if !explicit.is_empty() {
        return explicit;
    }
    if let Ok(val) = get_json::<Value>(port, "/local/workspace", Duration::from_secs(2)).await
        && let Some(root) = val.get("root").and_then(|v| v.as_str())
    {
        return vec![PathBuf::from(root)];
    }
    std::env::current_dir().map(|d| vec![d]).unwrap_or_default()
}

/// Runs `gemlatch task cleanup-chats` to delete whitelisted GemLatch-created chats from Gemini Web.
pub async fn run_cleanup_chats(
    port: u16,
    cdp_port: u16,
    workspaces: Vec<PathBuf>,
    dry_run: bool,
    limit: usize,
) -> i32 {
    let resolved = resolve_cleanup_workspaces(port, workspaces).await;
    let all_candidates = collect_report_chat_ids(&resolved);
    let discovered = all_candidates.len();
    let targets: Vec<ChatCleanupCandidate> = all_candidates.into_iter().take(limit).collect();

    let ws_strings: Vec<String> = resolved
        .iter()
        .map(|p| p.display().to_string())
        .collect();

    if dry_run || targets.is_empty() {
        let summary = CleanupSummary {
            workspaces: ws_strings,
            discovered,
            attempted: 0,
            dry_run,
            deleted: Vec::new(),
            not_found: Vec::new(),
            failed: Vec::new(),
            candidates: targets,
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&summary).unwrap_or_default()
        );
        return EXIT_COMPLETED;
    }

    let cdp = match connect_gemini_tab_for_cleanup(cdp_port, None).await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("gemlatch task cleanup-chats: {err}");
            return EXIT_CDP_UNAVAILABLE;
        }
    };

    let mut deleted = Vec::new();
    let mut not_found = Vec::new();
    let mut failed = Vec::new();
    for item in &targets {
        match delete_gemini_chat_via_cdp(&cdp, &item.chat_id).await {
            Ok(DeleteChatOutcome::Deleted) => deleted.push(item.chat_id.clone()),
            Ok(DeleteChatOutcome::NotFoundInSidebar) => not_found.push(item.chat_id.clone()),
            Err(error) => failed.push(CleanupFailure {
                chat_id: item.chat_id.clone(),
                error,
            }),
        }
    }

    let summary = CleanupSummary {
        workspaces: ws_strings,
        discovered,
        attempted: targets.len(),
        dry_run: false,
        deleted,
        not_found,
        failed,
        candidates: Vec::new(),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&summary).unwrap_or_default()
    );
    EXIT_COMPLETED
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn extract_gemini_chat_id_parses_app_and_rejects_non_chat_urls() {
        assert_eq!(
            extract_gemini_chat_id("https://gemini.google.com/app/745d6f82f50170cc?hl=en")
                .as_deref(),
            Some("745d6f82f50170cc")
        );
        assert_eq!(
            extract_gemini_chat_id("https://gemini.google.com/u/1/app/abc_123-XYZ").as_deref(),
            Some("abc_123-XYZ")
        );
        assert_eq!(
            extract_gemini_chat_id("https://gemini.google.com/app?hl=en"),
            None
        );
        assert_eq!(
            extract_gemini_chat_id("https://gemini.google.com/usage"),
            None
        );
        assert_eq!(
            extract_gemini_chat_id("https://example.com/app/745d6f82f50170cc"),
            None
        );
    }

    #[test]
    fn collect_report_chat_ids_deduplicates_and_ignores_invalid_urls() {
        let dir = tempdir().unwrap();
        let reports = dir.path().join(".mcp-trash").join("reports");
        fs::create_dir_all(&reports).unwrap();
        fs::write(
            reports.join("task_20261217_010000_aaa.json"),
            r#"{"task_id":"t1","chat_url":"https://gemini.google.com/app/chat111?hl=en"}"#,
        )
        .unwrap();
        fs::write(
            reports.join("task_20261217_020000_bbb.json"),
            r#"{"task_id":"t2","chat_url":"https://gemini.google.com/app/chat111"}"#,
        )
        .unwrap();
        fs::write(
            reports.join("task_20261217_030000_ccc.json"),
            r#"{"task_id":"t3","chat_url":"https://gemini.google.com/app/chat222"}"#,
        )
        .unwrap();
        fs::write(
            reports.join("task_20261217_040000_ddd.json"),
            r#"{"task_id":"t4","chat_url":"https://gemini.google.com/app?hl=en"}"#,
        )
        .unwrap();

        let items = collect_report_chat_ids(&[dir.path().to_path_buf()]);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].chat_id, "chat222");
        assert_eq!(items[1].chat_id, "chat111");
    }
}
