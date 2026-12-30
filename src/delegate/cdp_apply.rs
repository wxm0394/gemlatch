//! Pure-CDP structured patch-apply and local acceptance runner.
//!
//! Enables secondary/free-plan Google accounts (e.g. `/u/1/app?hl=en` on Gemini Helium)
//! that lack Gemini Web MCP Connectors to perform atomic, sandboxed, snapshot-backed
//! code edits + local acceptance checks—either directly via `gemlatch ask --apply`
//! or automatically when `gemlatch delegate --fallback-account <N>` falls back from
//! a stalled primary Neon session.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::budgets::{TASK_INPUT_BYTES, check_bytes, read_file};
use crate::process::apply_clean_subprocess_env;
use crate::sandbox::{SandboxPath, is_sensitive_filename};
use crate::snapshot::SnapshotManager;

use super::ask::{AskFailure, AskOptions, execute_ask};
use super::{
    DelegateError, DelegateErrorKind, EXIT_COMPLETED, EXIT_FAILED, EXIT_TIMED_OUT, OutputFormat,
    emit_error_json,
};

const PATCH_START_MARKER: &str = "<<<GEMLATCH_PATCH_JSON>>>";
const PATCH_END_MARKER: &str = "<<<END_GEMLATCH_PATCH_JSON>>>";
const DEFAULT_ACCEPTANCE_CMD_TIMEOUT_SEC: u64 = 180;
const MAX_AUTO_CONTEXT_FILES: usize = 12;
const MAX_AUTO_FILE_BYTES: usize = 32 * 1024;
const MAX_FALLBACK_CONTEXT_BYTES: usize = 192 * 1024;
const MAX_FALLBACK_TREE_ENTRIES: usize = 60;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CdpPatchEdit {
    pub path: String,
    #[serde(default)]
    pub old_str: String,
    #[serde(default)]
    pub new_str: String,
    #[serde(default)]
    pub create: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CdpPatchPayload {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub edits: Vec<CdpPatchEdit>,
}

#[derive(Clone, Debug)]
pub struct CdpApplyOutcome {
    pub snapshot_id: Option<String>,
    pub modified_files: Vec<String>,
    pub summary: String,
}

#[derive(Clone, Debug)]
pub struct CdpAcceptanceResult {
    pub all_passed: bool,
    pub summary_lines: Vec<String>,
    pub blockers: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct CdpApplyRequest {
    pub prompt: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub acceptance_commands: Vec<String>,
    pub workspace: PathBuf,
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
    pub report_path: Option<PathBuf>,
}

pub(super) fn persist_fallback_report(
    report_path: Option<&Path>,
    payload: &serde_json::Value,
) -> Option<String> {
    let path = report_path?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::create_dir_all(parent)
    {
        eprintln!(
            "gemlatch: failed to create parent directory for --report-path '{}': {err}",
            path.display()
        );
        return None;
    }
    match serde_json::to_string_pretty(payload) {
        Ok(text) => {
            if let Err(err) = fs::write(path, format!("{text}
")) {
                eprintln!(
                    "gemlatch: failed to write --report-path '{}': {err}",
                    path.display()
                );
                None
            } else {
                Some(path.display().to_string())
            }
        }
        Err(err) => {
            eprintln!("gemlatch: failed to serialize --report-path JSON: {err}");
            None
        }
    }
}

pub fn parse_fallback_account(cli: Option<u32>, env_val: Option<&str>) -> Option<u32> {
    if cli.is_some() {
        return cli;
    }
    env_val.and_then(|raw| raw.trim().parse::<u32>().ok())
}

/// Resolve workspace-relative context hints (stripping optional `:line` or `#symbol` suffixes)
/// into existing readable file paths for pure-CDP embedding.
pub fn resolve_context_paths(workspace: &Path, hints: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for hint in hints {
        let trimmed = hint.trim();
        if trimmed.is_empty() {
            continue;
        }
        let without_symbol = trimmed.split('#').next().unwrap_or(trimmed);
        let candidate_raw = strip_line_range_suffix(without_symbol);
        let p = PathBuf::from(candidate_raw);
        let full = if p.is_absolute() {
            p
        } else {
            workspace.join(&p)
        };
        if full.is_file() && !is_sensitive_filename(&full) && !out.contains(&full) {
            out.push(full);
        }
    }
    out
}

fn strip_line_range_suffix(raw: &str) -> &str {
    // Strip trailing `:12-34` or `:12` while preserving Windows drive prefixes like `C:\foo`.
    let Some(idx) = raw.rfind(':') else {
        return raw;
    };
    if idx <= 1 {
        return raw;
    }
    let suffix = &raw[idx + 1..];
    if !suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'-')
    {
        &raw[..idx]
    } else {
        raw
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrepackedContextSummary {
    pub prompt: String,
    pub packed_files: usize,
    pub packed_bytes: usize,
    pub included_tree: bool,
}

fn parse_context_hint(raw: &str) -> (&str, Option<(usize, usize)>) {
    let without_symbol = raw.trim().split('#').next().unwrap_or(raw).trim();
    let Some(idx) = without_symbol.rfind(':') else {
        return (without_symbol, None);
    };
    if idx <= 1 {
        return (without_symbol, None);
    }
    let suffix = &without_symbol[idx + 1..];
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'-')
    {
        return (without_symbol, None);
    }
    let path = &without_symbol[..idx];
    if let Some((a, b)) = suffix.split_once('-') {
        if let (Ok(start), Ok(end)) = (a.parse::<usize>(), b.parse::<usize>())
            && start >= 1
            && end >= start
        {
            return (path, Some((start, end)));
        }
        return (path, None);
    }
    if let Ok(line) = suffix.parse::<usize>()
        && line >= 1
    {
        let start = line.saturating_sub(40).max(1);
        let end = line.saturating_add(40);
        return (path, Some((start, end)));
    }
    (path, None)
}

fn clean_candidate_token(tok: &str) -> &str {
    tok.trim_matches(|c: char| {
        matches!(
            c,
            '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | '，' | '。' | '；' | '（' | '）' | '【' | '】'
        )
    })
    .trim_end_matches('.')
}

fn looks_like_workspace_path(token: &str) -> bool {
    if token.is_empty()
        || token.contains("://")
        || token.starts_with("http:")
        || token.starts_with("https:")
        || token.len() > 240
    {
        return false;
    }
    let (path, _) = parse_context_hint(token);
    if path.is_empty() || path.starts_with('-') {
        return false;
    }
    if path.contains('/') {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    const EXTS: &[&str] = &[
        ".rs", ".py", ".js", ".ts", ".tsx", ".jsx", ".go", ".c", ".h", ".cpp", ".hpp", ".md",
        ".txt", ".ini", ".toml", ".yaml", ".yml", ".json", ".sh", ".cfg", ".xml", ".sql",
    ];
    EXTS.iter().any(|ext| lower.ends_with(ext))
}

fn extract_candidate_hints(texts: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for text in texts {
        for raw_tok in text.split_whitespace() {
            let cleaned = clean_candidate_token(raw_tok);
            if looks_like_workspace_path(cleaned) && !out.iter().any(|x| x == cleaned) {
                out.push(cleaned.to_owned());
            }
        }
    }
    out
}

fn resolve_safe_workspace_file(workspace: &Path, candidate: &str) -> Option<PathBuf> {
    let p = PathBuf::from(candidate);
    let joined = if p.is_absolute() {
        p
    } else {
        workspace.join(&p)
    };
    if !joined.is_file() || is_sensitive_filename(&joined) {
        return None;
    }
    let canon_ws = fs::canonicalize(workspace).ok()?;
    let canon_file = fs::canonicalize(&joined).ok()?;
    if !canon_file.starts_with(&canon_ws) {
        return None;
    }
    if is_sensitive_filename(&canon_file) {
        return None;
    }
    Some(canon_file)
}

/// Collect explicit `--context-file` paths plus safely auto-discovered UTF-8 files
/// referenced in the task prompt/constraints/acceptance criteria (used by pure-CDP fallback).
pub fn collect_fallback_context_files(
    workspace: &Path,
    explicit_hints: &[String],
    prompt: &str,
    constraints: &[String],
    acceptance_criteria: &[String],
) -> Vec<PathBuf> {
    let mut out = resolve_context_paths(workspace, explicit_hints);
    let mut total_bytes: usize = out
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len() as usize))
        .sum();
    let mut auto_added = 0usize;

    let mut texts: Vec<&str> = vec![prompt];
    for c in constraints {
        texts.push(c.as_str());
    }
    for a in acceptance_criteria {
        texts.push(a.as_str());
    }

    for hint in extract_candidate_hints(&texts) {
        if auto_added >= MAX_AUTO_CONTEXT_FILES || total_bytes >= MAX_FALLBACK_CONTEXT_BYTES {
            break;
        }
        let (path_str, _) = parse_context_hint(&hint);
        let Some(full) = resolve_safe_workspace_file(workspace, path_str) else {
            continue;
        };
        if out.iter().any(|existing| {
            fs::canonicalize(existing).ok().as_deref() == Some(full.as_path())
        }) {
            continue;
        }
        let Ok(meta) = fs::metadata(&full) else {
            continue;
        };
        let len = meta.len() as usize;
        // For cdp_apply exact old_str patching, only auto-embed complete files within budget.
        if len == 0 || len > MAX_AUTO_FILE_BYTES || total_bytes + len > MAX_FALLBACK_CONTEXT_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(&full) else {
            continue;
        };
        if std::str::from_utf8(&bytes).is_err() {
            continue;
        }
        total_bytes += len;
        auto_added += 1;
        out.push(full);
    }
    out
}

fn slice_utf8_with_line_numbers(text: &str, range: Option<(usize, usize)>, max_bytes: usize) -> (String, bool) {
    let mut out = String::new();
    let mut truncated = false;
    let lines: Vec<&str> = text.lines().collect();
    let (start_idx, end_idx) = match range {
        Some((s, e)) => (s.saturating_sub(1).min(lines.len()), e.min(lines.len())),
        None => (0, lines.len()),
    };
    for (idx, line) in lines[start_idx..end_idx].iter().enumerate() {
        let lineno = start_idx + idx + 1;
        let formatted = format!("{lineno}: {line}\n");
        if out.len() + formatted.len() > max_bytes {
            truncated = true;
            break;
        }
        out.push_str(&formatted);
    }
    (out, truncated)
}

fn collect_shallow_workspace_tree(workspace: &Path) -> Option<String> {
    let entries = fs::read_dir(workspace).ok()?;
    let mut names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type().ok().is_some_and(|t| t.is_dir());
        names.push(if is_dir { format!("{name}/") } else { name });
    }
    names.sort();
    let total = names.len();
    names.truncate(MAX_FALLBACK_TREE_ENTRIES);
    if names.is_empty() {
        return None;
    }
    let mut out = names.join("\n");
    if total > MAX_FALLBACK_TREE_ENTRIES {
        out.push_str(&format!("\n... ({} more entries)", total - MAX_FALLBACK_TREE_ENTRIES));
    }
    Some(out)
}

/// Build a self-contained pure-CDP read-only fallback prompt with locally pre-packed
/// workspace context (explicit hints + auto-discovered referenced files + shallow tree
/// when no files match). Keeps total size bounded under `TASK_INPUT_BYTES`.
pub fn build_fallback_ask_prompt(
    req: &CdpApplyRequest,
    explicit_hints: &[String],
) -> PrepackedContextSummary {
    let mut out = String::from(
        "You are operating in GemLatch pure-CDP read-only fallback mode (no MCP tool access). \
         Do NOT attempt to call tools. Rely ONLY on the pre-packed local workspace context below. \
         If a specific file or detail is missing from the pre-packed context, explicitly state what is missing instead of guessing.\n\n## Task\n",
    );
    out.push_str(req.prompt.trim());

    if !req.constraints.is_empty() {
        out.push_str("\n\n## Constraints\n");
        for item in &req.constraints {
            out.push_str("- ");
            out.push_str(item.trim());
            out.push('\n');
        }
    }
    if !req.acceptance_criteria.is_empty() {
        out.push_str("\n\n## Acceptance Criteria\n");
        for item in &req.acceptance_criteria {
            out.push_str("- ");
            out.push_str(item.trim());
            out.push('\n');
        }
    }

    let mut texts: Vec<&str> = vec![req.prompt.as_str()];
    for c in &req.constraints {
        texts.push(c.as_str());
    }
    for a in &req.acceptance_criteria {
        texts.push(a.as_str());
    }

    let mut ordered_hints: Vec<(String, bool)> = explicit_hints
        .iter()
        .map(|h| (h.trim().to_owned(), true))
        .collect();
    for auto in extract_candidate_hints(&texts) {
        if !ordered_hints.iter().any(|(h, _)| h == &auto) {
            ordered_hints.push((auto, false));
        }
    }

    let mut seen: Vec<(PathBuf, Option<(usize, usize)>)> = Vec::new();
    let mut packed_files = 0usize;
    let mut packed_bytes = 0usize;
    let mut context_section = String::new();
    let canon_ws = fs::canonicalize(&req.workspace).ok();

    for (hint, is_explicit) in ordered_hints {
        if hint.is_empty() {
            continue;
        }
        if !is_explicit && packed_files >= MAX_AUTO_CONTEXT_FILES {
            break;
        }
        let remaining_budget = MAX_FALLBACK_CONTEXT_BYTES.saturating_sub(packed_bytes);
        if remaining_budget < 256 {
            break;
        }
        let (path_str, line_range) = parse_context_hint(&hint);
        let Some(full) = resolve_safe_workspace_file(&req.workspace, path_str) else {
            continue;
        };
        if seen.contains(&(full.clone(), line_range)) {
            continue;
        }
        let per_file_cap = if is_explicit {
            remaining_budget
        } else {
            MAX_AUTO_FILE_BYTES.min(remaining_budget)
        };
        let Ok(bytes) = read_file(&full, MAX_FALLBACK_CONTEXT_BYTES.max(per_file_cap)) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let (excerpt, truncated) = slice_utf8_with_line_numbers(text, line_range, per_file_cap);
        if excerpt.is_empty() {
            continue;
        }
        let display_rel = canon_ws
            .as_deref()
            .and_then(|ws| full.strip_prefix(ws).ok())
            .unwrap_or(&full)
            .display()
            .to_string();
        let header = match line_range {
            Some((s, e)) => format!("\n\n### Context File: {display_rel}:{s}-{e}\n```\n"),
            None => format!("\n\n### Context File: {display_rel}\n```\n"),
        };
        let footer = if truncated {
            format!("```\n[truncated to {per_file_cap} bytes]")
        } else {
            "```".to_owned()
        };
        let chunk_len = header.len() + excerpt.len() + footer.len();
        if out.len() + context_section.len() + chunk_len > TASK_INPUT_BYTES {
            break;
        }
        context_section.push_str(&header);
        context_section.push_str(&excerpt);
        if !excerpt.ends_with('\n') {
            context_section.push('\n');
        }
        context_section.push_str(&footer);
        packed_files += 1;
        packed_bytes += excerpt.len();
        seen.push((full, line_range));
    }

    let mut included_tree = false;
    if packed_files == 0
        && let Some(tree) = collect_shallow_workspace_tree(&req.workspace)
    {
        let block = format!(
            "\n\n## Workspace Root Listing (shallow)\nWorkspace: `{}`\n```\n{tree}\n```",
            req.workspace.display()
        );
        if out.len() + block.len() <= TASK_INPUT_BYTES {
            out.push_str(&block);
            packed_bytes += tree.len();
            included_tree = true;
        }
    } else if !context_section.is_empty() {
        out.push_str("\n\n## Pre-packed Local Context");
        out.push_str(&context_section);
    }

    PrepackedContextSummary {
        prompt: out,
        packed_files,
        packed_bytes,
        included_tree,
    }
}

pub fn build_cdp_apply_prompt(
    base_prompt: &str,
    constraints: &[String],
    acceptance_criteria: &[String],
    workspace: &Path,
    context_files: &[PathBuf],
) -> Result<String, DelegateError> {
    let trimmed = base_prompt.trim();
    if trimmed.is_empty() {
        return Err(DelegateError::new(
            DelegateErrorKind::LocalError,
            "prompt must not be empty",
        ));
    }

    let mut out = String::from(
        "You are operating in GemLatch pure-CDP patch mode (no MCP tool calls). \
         Do NOT call any tools. Read the task and embedded files below, then output ONLY \
         a valid JSON object wrapped between exact markers so the local harness can apply your edits atomically:\n\n\
         <<<GEMLATCH_PATCH_JSON>>>\n\
         {\n  \"summary\": \"concise description of changes\",\n  \"edits\": [\n    {\n      \"path\": \"relative/path/from/workspace\",\n      \"old_str\": \"exact unique substring in existing file (empty string when create=true)\",\n      \"new_str\": \"replacement or full new file content\",\n      \"create\": false\n    }\n  ]\n}\n\
         <<<END_GEMLATCH_PATCH_JSON>>>\n\n\
         Rules:\n\
         - Every `path` must be relative to the workspace root.\n\
         - For existing files (`create: false`), `old_str` MUST match the current file content verbatim and occur EXACTLY ONCE.\n\
         - For brand-new files (`create: true`), set `old_str` to \"\" and put full file content in `new_str`.\n\
         - If no file edits are required, return `\"edits\": []`.\n\
         - Inside the markers, emit strict JSON only (no markdown fences, no comments).\n\n\
         ## Task\n",
    );
    out.push_str(trimmed);

    if !constraints.is_empty() {
        out.push_str("\n\n## Constraints\n");
        for item in constraints {
            out.push_str("- ");
            out.push_str(item.trim());
            out.push('\n');
        }
    }
    if !acceptance_criteria.is_empty() {
        out.push_str("\n\n## Acceptance Criteria\n");
        for item in acceptance_criteria {
            out.push_str("- ");
            out.push_str(item.trim());
            out.push('\n');
        }
    }

    for path in context_files {
        let full = if path.is_absolute() {
            path.clone()
        } else {
            workspace.join(path)
        };
        if is_sensitive_filename(&full) {
            return Err(DelegateError::new(
                DelegateErrorKind::LocalError,
                format!(
                    "refusing to embed sensitive --context-file '{}'",
                    path.display()
                ),
            ));
        }
        let bytes = read_file(&full, TASK_INPUT_BYTES).map_err(|err| {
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
        let display_rel = full
            .strip_prefix(workspace)
            .unwrap_or(path.as_path())
            .display()
            .to_string();
        out.push_str("\n\n### File: ");
        out.push_str(&display_rel);
        out.push_str("\n```\n");
        out.push_str(&text);
        if !text.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("```");
        check_bytes(out.len(), TASK_INPUT_BYTES, "composed cdp-apply prompt")
            .map_err(|err| DelegateError::new(DelegateErrorKind::LocalError, err.to_string()))?;
    }

    check_bytes(out.len(), TASK_INPUT_BYTES, "composed cdp-apply prompt")
        .map_err(|err| DelegateError::new(DelegateErrorKind::LocalError, err.to_string()))?;
    Ok(out)
}

pub fn parse_cdp_patch_reply(reply: &str) -> Result<CdpPatchPayload, String> {
    let candidate = extract_patch_json_candidate(reply)
        .ok_or_else(|| "reply did not contain a <<<GEMLATCH_PATCH_JSON>>> block or JSON object with \"edits\"".to_owned())?;
    let payload: CdpPatchPayload = serde_json::from_str(candidate.trim())
        .map_err(|err| format!("failed to parse patch JSON: {err}"))?;
    for (idx, edit) in payload.edits.iter().enumerate() {
        if edit.path.trim().is_empty() {
            return Err(format!("edit #{idx} has an empty path"));
        }
        if edit.create && !edit.old_str.is_empty() {
            return Err(format!(
                "edit #{idx} ('{}') sets create=true with non-empty old_str",
                edit.path
            ));
        }
        if !edit.create && edit.old_str.is_empty() {
            return Err(format!(
                "edit #{idx} ('{}') sets create=false with empty old_str",
                edit.path
            ));
        }
    }
    Ok(payload)
}

fn extract_patch_json_candidate(reply: &str) -> Option<&str> {
    if let Some(start_idx) = reply.rfind(PATCH_START_MARKER) {
        let after_start = &reply[start_idx + PATCH_START_MARKER.len()..];
        let body = if let Some(end_idx) = after_start.find(PATCH_END_MARKER) {
            &after_start[..end_idx]
        } else {
            after_start
        };
        let trimmed = strip_optional_json_fence(body.trim());
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    // Fallback: locate a fenced ```json block or outermost JSON object containing "edits".
    if let Some(fenced) = extract_last_json_fence(reply) {
        return Some(fenced);
    }
    let first_brace = reply.find('{')?;
    let last_brace = reply.rfind('}')?;
    if last_brace > first_brace {
        let slice = &reply[first_brace..=last_brace];
        if slice.contains("\"edits\"") {
            return Some(slice);
        }
    }
    None
}

fn strip_optional_json_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```json")
        && let Some(inner) = rest.trim_start().strip_suffix("```")
    {
        return inner.trim();
    }
    if let Some(rest) = trimmed.strip_prefix("```")
        && let Some(inner) = rest.trim_start().strip_suffix("```")
    {
        return inner.trim();
    }
    trimmed
}

fn extract_last_json_fence(reply: &str) -> Option<&str> {
    let mut search_from = 0usize;
    let mut last_match: Option<&str> = None;
    while let Some(rel_start) = reply[search_from..].find("```") {
        let fence_start = search_from + rel_start + 3;
        let after_ticks = &reply[fence_start..];
        let Some(nl) = after_ticks.find('\n') else {
            break;
        };
        let lang = after_ticks[..nl].trim();
        let body_start = fence_start + nl + 1;
        let Some(rel_end) = reply[body_start..].find("```") else {
            break;
        };
        let body = reply[body_start..body_start + rel_end].trim();
        if (lang.is_empty() || lang.eq_ignore_ascii_case("json"))
            && body.starts_with('{')
            && body.contains("\"edits\"")
        {
            last_match = Some(body);
        }
        search_from = body_start + rel_end + 3;
    }
    last_match
}

pub fn apply_cdp_patch_edits(
    workspace: &Path,
    payload: &CdpPatchPayload,
) -> Result<CdpApplyOutcome, String> {
    if payload.edits.is_empty() {
        return Ok(CdpApplyOutcome {
            snapshot_id: None,
            modified_files: Vec::new(),
            summary: payload.summary.clone(),
        });
    }

    let sandbox = SandboxPath::new(workspace)
        .map_err(|err| format!("invalid workspace '{}': {err}", workspace.display()))?;
    let snapshot_mgr = SnapshotManager::with_sandbox(sandbox.clone());

    // Pre-validate and stage all target file contents in memory before touching disk.
    let mut staged: HashMap<PathBuf, String> = HashMap::new();
    let mut ordered_targets: Vec<PathBuf> = Vec::new();
    let mut created_in_batch: HashMap<PathBuf, bool> = HashMap::new();

    for (idx, edit) in payload.edits.iter().enumerate() {
        let resolved = sandbox
            .resolve_for_write(&edit.path)
            .map_err(|err| format!("edit #{idx} ('{}') blocked by sandbox: {err}", edit.path))?;
        if is_sensitive_filename(&resolved) {
            return Err(format!(
                "edit #{idx} ('{}') blocked: sensitive filename",
                edit.path
            ));
        }

        if edit.create {
            if resolved.exists() || staged.contains_key(&resolved) {
                return Err(format!(
                    "edit #{idx} ('{}') create=true failed: file already exists",
                    edit.path
                ));
            }
            staged.insert(resolved.clone(), edit.new_str.clone());
            created_in_batch.insert(resolved.clone(), true);
        } else {
            let current = if let Some(existing) = staged.get(&resolved) {
                existing.clone()
            } else {
                fs::read_to_string(&resolved).map_err(|err| {
                    format!(
                        "edit #{idx} ('{}') failed to read existing file: {err}",
                        edit.path
                    )
                })?
            };
            let match_count = current.matches(&edit.old_str).count();
            if match_count == 0 {
                return Err(format!(
                    "edit #{idx} ('{}') failed: old_str not found in file",
                    edit.path
                ));
            }
            if match_count > 1 {
                return Err(format!(
                    "edit #{idx} ('{}') failed: old_str matched {match_count} times (must be unique)",
                    edit.path
                ));
            }
            let updated = current.replacen(&edit.old_str, &edit.new_str, 1);
            staged.insert(resolved.clone(), updated);
        }

        if !ordered_targets.contains(&resolved) {
            ordered_targets.push(resolved);
        }
    }

    let snapshot_id = snapshot_mgr
        .create_snapshot(&ordered_targets)
        .map_err(|err| format!("failed to create recovery snapshot: {err}"))?;

    for target in &ordered_targets {
        if created_in_batch.get(target).copied().unwrap_or(false)
            && let Some(parent) = target.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            let _ = snapshot_mgr.restore_snapshot(Some(&snapshot_id));
            return Err(format!(
                "failed to create parent directory for '{}': {err} (snapshot {snapshot_id} restored)",
                target.display()
            ));
        }
        let content = staged
            .get(target)
            .expect("staged content must exist for every ordered target");
        if let Err(err) = fs::write(target, content.as_bytes()) {
            let _ = snapshot_mgr.restore_snapshot(Some(&snapshot_id));
            return Err(format!(
                "failed to write '{}': {err} (snapshot {snapshot_id} restored)",
                target.display()
            ));
        }
    }

    let modified_files = ordered_targets
        .iter()
        .map(|p| sandbox.display_path(p))
        .collect();

    Ok(CdpApplyOutcome {
        snapshot_id: Some(snapshot_id),
        modified_files,
        summary: payload.summary.clone(),
    })
}

async fn run_cdp_acceptance(
    workspace: &Path,
    commands: &[String],
) -> CdpAcceptanceResult {
    let mut summary_lines = Vec::new();
    let mut blockers = Vec::new();
    let mut all_passed = true;

    for raw_cmd in commands {
        let cmd_str = raw_cmd.trim();
        if cmd_str.is_empty() {
            continue;
        }
        if cmd_str.starts_with("preset:") {
            summary_lines.push(format!("[SKIP] {cmd_str} (gateway preset not supported in pure-CDP mode)"));
            continue;
        }

        #[cfg(windows)]
        let mut command = {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", cmd_str]);
            c
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", cmd_str]);
            c
        };

        apply_clean_subprocess_env(&mut command);
        command.current_dir(workspace);
        command.stdin(std::process::Stdio::null());
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());

        match tokio::time::timeout(
            Duration::from_secs(DEFAULT_ACCEPTANCE_CMD_TIMEOUT_SEC),
            command.output(),
        )
        .await
        {
            Ok(Ok(output)) if output.status.success() => {
                summary_lines.push(format!("[PASS] {cmd_str}"));
            }
            Ok(Ok(output)) => {
                all_passed = false;
                let code = output.status.code().unwrap_or(-1);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stdout = String::from_utf8_lossy(&output.stdout);
                let tail = if !stderr.trim().is_empty() {
                    stderr.trim()
                } else {
                    stdout.trim()
                };
                let snippet: String = tail.chars().take(400).collect();
                summary_lines.push(format!("[FAIL exit={code}] {cmd_str}"));
                blockers.push(format!("acceptance '{cmd_str}' exited {code}: {snippet}"));
            }
            Ok(Err(err)) => {
                all_passed = false;
                summary_lines.push(format!("[ERROR] {cmd_str}: {err}"));
                blockers.push(format!("acceptance '{cmd_str}' spawn error: {err}"));
            }
            Err(_) => {
                all_passed = false;
                summary_lines.push(format!("[TIMEOUT] {cmd_str}"));
                blockers.push(format!(
                    "acceptance '{cmd_str}' timed out after {DEFAULT_ACCEPTANCE_CMD_TIMEOUT_SEC}s"
                ));
            }
        }
    }

    CdpAcceptanceResult {
        all_passed,
        summary_lines,
        blockers,
    }
}

pub async fn run_cdp_apply_flow(req: CdpApplyRequest) -> i32 {
    let started = Instant::now();
    let composed_prompt = match build_cdp_apply_prompt(
        &req.prompt,
        &req.constraints,
        &req.acceptance_criteria,
        &req.workspace,
        &req.context_files,
    ) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("gemlatch cdp-apply: {}", err.message);
            if req.format == OutputFormat::Json {
                println!("{}", emit_error_json(&err));
            }
            return err.kind.exit_code();
        }
    };

    let ask_opts = AskOptions {
        prompt: composed_prompt,
        // Context files were already embedded with workspace-relative headers above.
        context_files: Vec::new(),
        account: req.account,
        cdp_port: req.cdp_port,
        tab_url: req.tab_url,
        web_model_candidates: req.web_model_candidates,
        timeout_sec: req.timeout_sec,
        delete_chat_after: req.delete_chat_after,
        keep_tab: req.keep_tab,
        format: req.format,
        selectors_path: req.selectors_path,
        apply: false,
        workspace: None,
        acceptance_commands: Vec::new(),
        report_path: None,
    };

    let ask_res = match execute_ask(&ask_opts).await {
        Ok(res) => res,
        Err(AskFailure::Delegate(err)) => {
            eprintln!("gemlatch cdp-apply: {}", err.message);
            if req.format == OutputFormat::Json {
                println!("{}", emit_error_json(&err));
            }
            return err.kind.exit_code();
        }
        Err(AskFailure::TimedOut { message, chat_url }) => {
            eprintln!("gemlatch cdp-apply: {message}");
            let mut body = json!({
                "ok": false,
                "mode": "cdp_apply",
                "status": "timed_out",
                "exit_code": EXIT_TIMED_OUT,
                "exit_reason": "timed_out",
                "reason": "timed_out",
                "error": message,
                "chat_url": chat_url,
            });
            if let Some(saved) = persist_fallback_report(req.report_path.as_deref(), &body) {
                body["report_path"] = json!(saved);
            }
            if req.format == OutputFormat::Json {
                println!("{body}");
            }
            return EXIT_TIMED_OUT;
        }
    };

    let payload = match parse_cdp_patch_reply(&ask_res.reply) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("gemlatch cdp-apply: {err}");
            let mut body = json!({
                "ok": false,
                "mode": "cdp_apply",
                "status": "failed",
                "exit_code": EXIT_FAILED,
                "exit_reason": "failed",
                "account": ask_res.account,
                "chat_url": ask_res.chat_url,
                "error": err,
                "reply": ask_res.reply,
            });
            if let Some(saved) = persist_fallback_report(req.report_path.as_deref(), &body) {
                body["report_path"] = json!(saved);
            }
            if req.format == OutputFormat::Json {
                println!("{body}");
            }
            return EXIT_FAILED;
        }
    };

    let outcome = match apply_cdp_patch_edits(&req.workspace, &payload) {
        Ok(o) => o,
        Err(err) => {
            eprintln!("gemlatch cdp-apply: {err}");
            let mut body = json!({
                "ok": false,
                "mode": "cdp_apply",
                "status": "failed",
                "exit_code": EXIT_FAILED,
                "exit_reason": "failed",
                "account": ask_res.account,
                "chat_url": ask_res.chat_url,
                "error": err,
            });
            if let Some(saved) = persist_fallback_report(req.report_path.as_deref(), &body) {
                body["report_path"] = json!(saved);
            }
            if req.format == OutputFormat::Json {
                println!("{body}");
            }
            return EXIT_FAILED;
        }
    };

    let mut acceptance_passed: Option<bool> = None;
    let mut acceptance_summary: Vec<String> = Vec::new();
    let mut rolled_back = false;

    if !req.acceptance_commands.is_empty() {
        let acc = run_cdp_acceptance(&req.workspace, &req.acceptance_commands).await;
        acceptance_passed = Some(acc.all_passed);
        acceptance_summary = acc.summary_lines;
        if !acc.all_passed {
            if let Some(ref snap_id) = outcome.snapshot_id
                && let Ok(mgr) = SnapshotManager::new(&req.workspace)
                && mgr.restore_snapshot(Some(snap_id)).is_ok()
            {
                rolled_back = true;
            }
            let elapsed_ms = started.elapsed().as_millis() as u64;
            eprintln!(
                "gemlatch cdp-apply: local acceptance failed (rolled_back={rolled_back}): {}",
                acc.blockers.join("; ")
            );
            let mut body = json!({
                "ok": false,
                "mode": "cdp_apply",
                "status": "failed",
                "exit_code": EXIT_FAILED,
                "exit_reason": "failed",
                "account": ask_res.account,
                "chat_url": ask_res.chat_url,
                "web_model": ask_res.web_model,
                "elapsed_ms": elapsed_ms,
                "snapshot_id": outcome.snapshot_id,
                "rolled_back": rolled_back,
                "modified_files": outcome.modified_files,
                "summary": outcome.summary,
                "acceptance_passed": false,
                "acceptance_summary": acceptance_summary,
                "blockers": acc.blockers,
            });
            if let Some(saved) = persist_fallback_report(req.report_path.as_deref(), &body) {
                body["report_path"] = json!(saved);
            }
            if req.format == OutputFormat::Json {
                println!("{body}");
            }
            return EXIT_FAILED;
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let mut body = json!({
        "ok": true,
        "mode": "cdp_apply",
        "status": "completed",
        "exit_code": EXIT_COMPLETED,
        "exit_reason": "completed",
        "account": ask_res.account,
        "chat_url": ask_res.chat_url,
        "web_model": ask_res.web_model,
        "elapsed_ms": elapsed_ms,
        "chat_deleted": ask_res.chat_deleted,
        "snapshot_id": outcome.snapshot_id,
        "modified_files": outcome.modified_files,
        "summary": outcome.summary,
        "acceptance_passed": acceptance_passed,
        "acceptance_summary": acceptance_summary,
    });
    if let Some(saved) = persist_fallback_report(req.report_path.as_deref(), &body) {
        body["report_path"] = json!(saved);
    }
    match req.format {
        OutputFormat::Markdown => {
            println!("Applied {} file(s) via /u/{}/ pure-CDP mode.", outcome.modified_files.len(), ask_res.account);
            if !outcome.summary.is_empty() {
                println!("Summary: {}", outcome.summary);
            }
            for f in &outcome.modified_files {
                println!("- {f}");
            }
            if let Some(ref snap) = outcome.snapshot_id {
                println!("Snapshot: {snap}");
            }
            for line in &acceptance_summary {
                println!("{line}");
            }
        }
        OutputFormat::Json => {
            println!("{body}");
        }
    }
    EXIT_COMPLETED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_marked_and_fenced_patch_json() {
        let marked = "Here are the changes:\n<<<GEMLATCH_PATCH_JSON>>>\n{\"summary\":\"update greeting\",\"edits\":[{\"path\":\"src/a.txt\",\"old_str\":\"hello\",\"new_str\":\"world\",\"create\":false}]}\n<<<END_GEMLATCH_PATCH_JSON>>>\nDone.";
        let parsed = parse_cdp_patch_reply(marked).expect("marked JSON should parse");
        assert_eq!(parsed.summary, "update greeting");
        assert_eq!(parsed.edits.len(), 1);
        assert_eq!(parsed.edits[0].path, "src/a.txt");

        let fenced = "```json\n{\"summary\":\"create file\",\"edits\":[{\"path\":\"new.txt\",\"old_str\":\"\",\"new_str\":\"abc\",\"create\":true}]}\n```";
        let parsed2 = parse_cdp_patch_reply(fenced).expect("fenced JSON should parse");
        assert_eq!(parsed2.edits.len(), 1);
        assert!(parsed2.edits[0].create);
    }

    #[test]
    fn applies_edits_atomically_and_blocks_traversal_and_sensitive_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::write(root.join("hello.txt"), "line1\nline2\n").unwrap();

        let payload = CdpPatchPayload {
            summary: "edit and create".into(),
            edits: vec![
                CdpPatchEdit {
                    path: "hello.txt".into(),
                    old_str: "line2".into(),
                    new_str: "line2_updated".into(),
                    create: false,
                },
                CdpPatchEdit {
                    path: "sub/new.txt".into(),
                    old_str: String::new(),
                    new_str: "brand new\n".into(),
                    create: true,
                },
            ],
        };
        let outcome = apply_cdp_patch_edits(root, &payload).expect("apply should succeed");
        assert!(outcome.snapshot_id.is_some());
        assert_eq!(outcome.modified_files.len(), 2);
        assert_eq!(
            fs::read_to_string(root.join("hello.txt")).unwrap(),
            "line1\nline2_updated\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("sub/new.txt")).unwrap(),
            "brand new\n"
        );

        // Path traversal must be rejected before any write.
        let bad_traversal = CdpPatchPayload {
            summary: "escape".into(),
            edits: vec![CdpPatchEdit {
                path: "../outside.txt".into(),
                old_str: String::new(),
                new_str: "nope".into(),
                create: true,
            }],
        };
        assert!(apply_cdp_patch_edits(root, &bad_traversal).is_err());

        // Sensitive filename must be rejected.
        let bad_secret = CdpPatchPayload {
            summary: "secret".into(),
            edits: vec![CdpPatchEdit {
                path: ".env".into(),
                old_str: String::new(),
                new_str: "SECRET=1".into(),
                create: true,
            }],
        };
        assert!(apply_cdp_patch_edits(root, &bad_secret).is_err());
    }

    #[test]
    fn strip_line_range_suffix_preserves_windows_drive_and_strips_ranges() {
        assert_eq!(strip_line_range_suffix("src/main.rs:10-20"), "src/main.rs");
        assert_eq!(strip_line_range_suffix("src/main.rs:42"), "src/main.rs");
        assert_eq!(strip_line_range_suffix("src/main.rs"), "src/main.rs");
        assert_eq!(strip_line_range_suffix("C:\\repo\\a.rs"), "C:\\repo\\a.rs");
    }

    #[test]
    fn persist_fallback_report_writes_structured_json_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let report_file = dir.path().join("nested/report.json");
        let payload = json!({
            "ok": true,
            "status": "completed",
            "exit_code": 0,
            "summary": "applied",
        });
        let saved = persist_fallback_report(Some(&report_file), &payload)
            .expect("report path should be saved");
        assert!(saved.ends_with("report.json"));
        let raw = fs::read_to_string(&report_file).expect("report file readable");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed["status"], "completed");
        assert_eq!(parsed["exit_code"], 0);
    }

    #[test]
    fn build_fallback_ask_prompt_auto_packs_referenced_files_and_skips_sensitive_and_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn alpha() -> i32 {
    42
}
",
        )
        .unwrap();
        fs::write(root.join(".env"), "API_KEY=secret
").unwrap();

        let req = CdpApplyRequest {
            prompt: "Inspect `src/lib.rs:1-3`, check `.env`, and ignore `../outside.txt`.".into(),
            constraints: vec!["Read-only verification".into()],
            acceptance_criteria: vec!["Cite exact return value".into()],
            acceptance_commands: Vec::new(),
            workspace: root.to_path_buf(),
            context_files: Vec::new(),
            account: Some(1),
            cdp_port: 9222,
            tab_url: None,
            web_model_candidates: Vec::new(),
            timeout_sec: 120,
            delete_chat_after: false,
            keep_tab: false,
            format: OutputFormat::Json,
            selectors_path: None,
            report_path: None,
        };

        let packed = build_fallback_ask_prompt(&req, &[]);
        assert_eq!(packed.packed_files, 1);
        assert!(!packed.included_tree);
        assert!(packed.prompt.contains("src/lib.rs:1-3"));
        assert!(packed.prompt.contains("pub fn alpha() -> i32"));
        assert!(!packed.prompt.contains("API_KEY=secret"));
        assert!(packed.prompt.contains("## Constraints"));
        assert!(packed.prompt.contains("## Acceptance Criteria"));
    }

    #[test]
    fn build_fallback_ask_prompt_includes_shallow_tree_when_no_files_match() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("README.md"), "# Demo
").unwrap();

        let req = CdpApplyRequest {
            prompt: "Summarize the project layout".into(),
            constraints: Vec::new(),
            acceptance_criteria: Vec::new(),
            acceptance_commands: Vec::new(),
            workspace: root.to_path_buf(),
            context_files: Vec::new(),
            account: Some(1),
            cdp_port: 9222,
            tab_url: None,
            web_model_candidates: Vec::new(),
            timeout_sec: 120,
            delete_chat_after: false,
            keep_tab: false,
            format: OutputFormat::Json,
            selectors_path: None,
            report_path: None,
        };

        let packed = build_fallback_ask_prompt(&req, &[]);
        assert_eq!(packed.packed_files, 0);
        assert!(packed.included_tree);
        assert!(packed.prompt.contains("docs/"));
        assert!(packed.prompt.contains("README.md"));
    }
}
