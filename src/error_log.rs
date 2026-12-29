//! Unified local JSONL error logging (`errors.jsonl`) for Gemini Web DOM faults.
//!
//! Writes strictly redacted, single-line JSON records compatible with OrchRuntime
//! and OrchTrail (`schema_version = 1`) without altering stdout/stderr contracts.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use serde_json::json;

use crate::clock::Utc;
use crate::gemini_dom::DomError;
use crate::redact::{RedactionConfig, Redactor, TextKind};

pub const ORCH_ERROR_LOG_ENV: &str = "ORCH_ERROR_LOG_PATH";
pub const GEMLATCH_ERROR_LOG_ENV: &str = "GEMLATCH_ERROR_LOG_PATH";
const MAX_ERROR_MESSAGE_BYTES: usize = 512;

static DEFAULT_REDACTOR: LazyLock<Redactor> = LazyLock::new(|| {
    Redactor::new(&RedactionConfig::default(), None).expect("default redaction rules are valid")
});

pub fn dom_error_code(err: &DomError) -> &'static str {
    match err {
        DomError::Cdp(_) => "cdp_error",
        DomError::Selectors(_) => "selectors_error",
        DomError::InputNotFound => "input_not_found",
        DomError::MentionNotSelected(_) => "mention_not_selected",
        DomError::SendFailed => "send_failed",
        DomError::DispatchBlocked(_) => "dispatch_blocked",
        DomError::ApprovalRequired { .. } => "approval_required",
        DomError::UiModeMismatch { .. } => "ui_mode_mismatch",
        DomError::ModelMismatch { .. } => "model_mismatch",
        DomError::ModelCandidatesMismatch { .. } => "model_candidates_mismatch",
        DomError::ModelUnverifiable { .. } => "model_unverifiable",
        DomError::AttachmentFailed(_) => "attachment_failed",
    }
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

pub fn is_safe_local_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() || raw.starts_with("//") || raw.starts_with(r"\\") {
        return false;
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return false;
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let ancestors: Vec<&Path> = abs.ancestors().collect();
    for candidate in ancestors.into_iter().rev() {
        match fs::symlink_metadata(candidate) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    return false;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        }
    }
    true
}

pub fn resolve_error_log_target() -> Option<PathBuf> {
    for var_name in [ORCH_ERROR_LOG_ENV, GEMLATCH_ERROR_LOG_ENV] {
        if let Ok(raw) = env::var(var_name) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let candidate = PathBuf::from(trimmed);
            return is_safe_local_path(&candidate).then_some(candidate);
        }
    }

    #[cfg(test)]
    {
        None
    }

    #[cfg(not(test))]
    {
        let exe = env::current_exe().ok()?;
        let exe_dir = exe.parent()?;
        if exe_dir.components().any(|comp| {
            comp.as_os_str().eq_ignore_ascii_case("debug")
                || comp.as_os_str().eq_ignore_ascii_case("deps")
        }) {
            return None;
        }
        for dir in exe_dir.ancestors().take(4) {
            let runtime_dir = dir.join(".runtime");
            if is_safe_local_path(&runtime_dir) && runtime_dir.is_dir() {
                let target = runtime_dir.join("errors.jsonl");
                if is_safe_local_path(&target) {
                    return Some(target);
                }
            }
        }
        None
    }
}

pub fn sanitize_error_text(raw: &str, max_bytes: usize) -> String {
    let mut cleaned = DEFAULT_REDACTOR.redact(TextKind::Output, raw);
    for (name, val) in env::vars() {
        let upper = name.to_ascii_uppercase();
        let trimmed = val.trim();
        if trimmed.len() >= 4
            && [
                "TOKEN",
                "SECRET",
                "PASSWORD",
                "CREDENTIAL",
                "API_KEY",
                "AUTH",
                "ENDPOINT",
            ]
            .iter()
            .any(|part| upper.contains(part))
        {
            cleaned = cleaned.replace(trimmed, "[REDACTED]");
        }
    }
    for home_var in ["USERPROFILE", "HOME"] {
        if let Ok(home) = env::var(home_var) {
            let trimmed = home.trim();
            if trimmed.len() >= 3 {
                cleaned = cleaned.replace(trimmed, "<HOME>");
                let slash = trimmed.replace('\\', "/");
                if slash != trimmed {
                    cleaned = cleaned.replace(&slash, "<HOME>");
                }
            }
        }
    }
    let scrubbed = scrub_local_paths(&cleaned);
    let collapsed = scrubbed.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_utf8(&collapsed, max_bytes)
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_owned()
}

fn is_path_boundary(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(ch) => {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '\'' | '(' | '[' | '{' | '=' | ',' | ';' | '`' | ':'
                )
        }
    }
}

fn is_path_terminator(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\'' | ')' | ']' | '}' | ',' | ';' | '`' | '<' | '>' | '|'
        )
}

fn scrub_local_paths(input: &str) -> String {
    let normalized = input.replace(r"\\?\", "");
    let chars: Vec<char> = normalized.chars().collect();
    let mut out = String::with_capacity(normalized.len());
    let mut i = 0;
    while i < chars.len() {
        let prev = if i == 0 { None } else { Some(chars[i - 1]) };
        if is_path_boundary(prev) {
            if i + 2 < chars.len()
                && chars[i].is_ascii_alphabetic()
                && chars[i + 1] == ':'
                && matches!(chars[i + 2], '\\' | '/')
            {
                i += 3;
                while i < chars.len() && !is_path_terminator(chars[i]) {
                    i += 1;
                }
                out.push_str("<LOCAL_PATH>");
                continue;
            }
            if i + 2 < chars.len()
                && chars[i] == '\\'
                && chars[i + 1] == '\\'
                && !chars[i + 2].is_whitespace()
            {
                i += 2;
                while i < chars.len() && !is_path_terminator(chars[i]) {
                    i += 1;
                }
                out.push_str("<LOCAL_PATH>");
                continue;
            }
            let rest: String = chars[i..chars.len().min(i + 7)].iter().collect();
            if rest.starts_with("/Users/") || rest.starts_with("/home/") {
                while i < chars.len() && !is_path_terminator(chars[i]) {
                    i += 1;
                }
                out.push_str("<LOCAL_PATH>");
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn write_dom_error_to(path: &Path, stage: &str, err: &DomError) -> std::io::Result<()> {
    if !is_safe_local_path(path) {
        return Ok(());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && !parent.is_dir()
    {
        return Ok(());
    }
    let record = json!({
        "schema_version": 1,
        "occurred_at": Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        "source": "gemlatch",
        "stage": sanitize_error_text(stage, 64),
        "code": dom_error_code(err),
        "build": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "message": sanitize_error_text(&err.to_string(), MAX_ERROR_MESSAGE_BYTES),
    });
    let mut line = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
    line.push(b'\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(&line)?;
    file.sync_data()?;
    Ok(())
}

pub fn record_dom_error(stage: &str, err: &DomError) {
    if let Some(target) = resolve_error_log_target() {
        let _ = write_dom_error_to(&target, stage, err);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn writes_unified_redacted_dom_error_record() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("errors.jsonl");
        let err = DomError::AttachmentFailed(
            r"upload failed for C:\Users\secret_dom_owner\private\doc.txt and /Users/alice/key.pem"
                .to_owned(),
        );
        write_dom_error_to(&log_path, "gemini_dom", &err).unwrap();

        let raw = fs::read_to_string(&log_path).unwrap();
        assert!(!raw.contains("secret_dom_owner"));
        assert!(!raw.contains("alice"));
        let entry: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(entry["schema_version"], 1);
        assert_eq!(entry["source"], "gemlatch");
        assert_eq!(entry["stage"], "gemini_dom");
        assert_eq!(entry["code"], "attachment_failed");
        assert!(entry["occurred_at"].as_str().unwrap().ends_with('Z'));
        assert!(entry["message"].as_str().unwrap().contains("<LOCAL_PATH>"));
    }
}
