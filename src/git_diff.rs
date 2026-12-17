//! Read-only Git diff, independent of the deliberately narrow scoped_exec allowlist.
use std::io;
use std::path::{Component, Path};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::process::{CaptureMode, run_with_capture};
use crate::redact::Redactor;
use crate::sandbox::{SandboxPath, strip_verbatim_prefix};
use tokio::time::{Duration, Instant};

#[path = "git_diff/symbol_summary.rs"]
mod symbol_summary;
pub(crate) use symbol_summary::summarize_task;

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitDiffArgs {
    /// Optional target directory/subpath (in unrestricted mode, may point outside root).
    #[serde(default)]
    pub subpath: Option<String>,
    /// Workspace-relative literal files/directories (or absolute paths in unrestricted mode); omitted or [] means this workspace.
    pub paths: Option<Vec<String>>,
    /// Compare the index instead of the working tree (git diff --cached).
    pub staged: Option<bool>,
    /// Optional commit/ref to compare against; resolved as a commit, never an option.
    pub base_ref: Option<String>,
    /// Unified context lines per hunk, default 3 (maximum 1000).
    pub context_lines: Option<u32>,
    /// Response byte budget, default from max_response_bytes (96 KiB).
    pub max_bytes: Option<usize>,
}

pub(crate) fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(strip_verbatim_prefix(root))
        .args(["--no-pager", "-c", "core.quotePath=false"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    // Do not let inherited repository selectors redirect this tool to another workspace.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_EXTERNAL_DIFF",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ] {
        command.env_remove(name);
    }
    command
}

pub async fn resolve_git_head(root: &Path) -> Option<String> {
    let mut command = git(root);
    command.args(["rev-parse", "--verify", "HEAD"]);
    let result = run_with_capture(
        command,
        3000,
        4096,
        CaptureMode::Prefix,
        CancellationToken::new(),
    )
    .await
    .ok()?;
    let head = result.stdout.trim();
    (result.exit_code == Some(0)
        && !result.timed_out
        && !result.truncated
        && matches!(head.len(), 40 | 64)
        && head.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| head.to_owned())
}

pub async fn diff(
    sandbox: &SandboxPath,
    args: GitDiffArgs,
    default_bytes: usize,
    redactor: &Redactor,
    cancel: CancellationToken,
) -> io::Result<(String, usize)> {
    let deadline = Instant::now() + Duration::from_millis(crate::guard::HARD_TIMEOUT_MS);
    let max_bytes = args.max_bytes.unwrap_or(default_bytes);
    if !(1024..=16 * 1024 * 1024).contains(&max_bytes) {
        return Err(io::Error::other(
            "git_diff max_bytes must be between 1024 and 16777216",
        ));
    }
    let context = args.context_lines.unwrap_or(3);
    if context > 1000 {
        return Err(io::Error::other("context_lines must not exceed 1000"));
    }
    let unrestricted = sandbox.is_unrestricted();
    let mut scope_file = None;
    let mut cwd = if let Some(sub) = args.subpath.as_deref() {
        if !unrestricted {
            let sub_path = Path::new(sub);
            if sub.is_empty()
                || sub_path.is_absolute()
                || sub_path
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
            {
                return Err(io::Error::other(
                    "git_diff subpath must be workspace-relative, without '..'",
                ));
            }
            super::tools::reject_reserved(sub_path)
                .map_err(|error| io::Error::other(error.to_string()))?;
        } else {
            super::tools::reject_reserved_with_mode(Path::new(sub), true)
                .map_err(|error| io::Error::other(error.to_string()))?;
        }
        let resolved = sandbox
            .resolve_existing_in_root(sub)
            .map_err(io::Error::other)?;
        if resolved.is_file() {
            if redactor.is_sensitive_read(Path::new(sub), &resolved) {
                return Err(io::Error::other("git_diff refused a sensitive file"));
            }
            scope_file = Some(resolved.clone());
            resolved
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| sandbox.root().to_path_buf())
        } else {
            resolved
        }
    } else {
        sandbox
            .resolve_existing_in_root(".")
            .map_err(io::Error::other)?
    };

    let raw_paths = args.paths.unwrap_or_default();
    if unrestricted && args.subpath.is_none() {
        for input in &raw_paths {
            let p = Path::new(input);
            if (p.is_absolute()
                || !sandbox
                    .resolve_for_write(p)
                    .is_ok_and(|r| r.starts_with(sandbox.root())))
                && let Ok(resolved) = sandbox.resolve_for_write(p)
            {
                let mut dir = if resolved.is_dir() {
                    resolved.as_path()
                } else {
                    resolved.parent().unwrap_or(sandbox.root())
                };
                while !dir.exists() {
                    match dir.parent() {
                        Some(parent) => dir = parent,
                        None => break,
                    }
                }
                if dir.is_dir() {
                    cwd = dir.to_path_buf();
                    break;
                }
            }
        }
    }

    let mut pathspecs = Vec::new();
    let filtered = !raw_paths.is_empty();
    let scope = scope_file.as_deref().unwrap_or(&cwd);
    for input in raw_paths {
        let path = Path::new(&input);
        if !unrestricted {
            if input.is_empty()
                || path.is_absolute()
                || path
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
            {
                return Err(io::Error::other(
                    "git_diff paths must be workspace-relative, without '..'",
                ));
            }
            super::tools::reject_reserved(path)
                .map_err(|error| io::Error::other(error.to_string()))?;
            // Also accept deleted tracked paths, validating the nearest existing parent.
            let resolved = sandbox.resolve_for_write(path).map_err(io::Error::other)?;
            if redactor.is_sensitive_read(path, &resolved) {
                return Err(io::Error::other("git_diff refused a sensitive file"));
            }
            let relative = resolved
                .strip_prefix(sandbox.root())
                .map_err(io::Error::other)?;
            super::tools::reject_reserved(relative)
                .map_err(|error| io::Error::other(error.to_string()))?;
            // Canonicalization validates containment, but Git pathspecs must keep
            // the caller's lexical path (an in-root symlink is itself a tracked file).
            let literal = path
                .components()
                .filter(|part| matches!(part, Component::Normal(_)))
                .collect::<std::path::PathBuf>();
            let absolute = sandbox.root().join(literal);
            let selected = if absolute.starts_with(scope) {
                absolute.as_path()
            } else if scope.starts_with(&absolute) {
                scope
            } else {
                continue;
            };
            let relative = selected
                .strip_prefix(&cwd)
                .map_err(io::Error::other)?
                .to_string_lossy()
                .replace('\\', "/");
            pathspecs.push(format!(
                ":(literal){}",
                if relative.is_empty() { "." } else { &relative }
            ));
        } else {
            if input.is_empty() {
                return Err(io::Error::other("git_diff paths must not be empty"));
            }
            super::tools::reject_reserved_with_mode(path, true)
                .map_err(|error| io::Error::other(error.to_string()))?;
            let resolved = sandbox.resolve_for_write(path).map_err(io::Error::other)?;
            if redactor.is_sensitive_read(path, &resolved) {
                return Err(io::Error::other("git_diff refused a sensitive file"));
            }
            let selected = if args.subpath.is_none() || resolved.starts_with(scope) {
                resolved.as_path()
            } else if scope.starts_with(&resolved) {
                scope
            } else {
                continue;
            };
            let spec = selected
                .strip_prefix(&cwd)
                .map(Path::to_path_buf)
                .unwrap_or_else(|_| strip_verbatim_prefix(selected).to_path_buf());
            let spec = spec.to_string_lossy().replace('\\', "/");
            pathspecs.push(format!(
                ":(literal){}",
                if spec.is_empty() { "." } else { &spec }
            ));
        }
    }
    if pathspecs.is_empty() {
        if filtered {
            return Ok(("(no tracked changes)\n".into(), 0));
        }
        let spec = scope
            .strip_prefix(&cwd)
            .map_err(io::Error::other)?
            .to_string_lossy()
            .replace('\\', "/");
        pathspecs.push(format!(
            ":(literal){}",
            if spec.is_empty() { "." } else { &spec }
        ));
    }
    // Exclude generated/internal paths even in an unfiltered diff. Pathspec magic
    // comes only from us; callers' strings above are always literal pathspecs.
    for name in [".git", ".mcp-trash", "target", "node_modules"] {
        pathspecs.push(format!(":(exclude,glob)**/{name}/**"));
        pathspecs.push(format!(":(exclude,glob){name}/**"));
    }
    let root = cwd;
    let base = if let Some(base) = args.base_ref {
        if base.is_empty()
            || base.starts_with('-')
            || base.len() > 1024
            || base.chars().any(char::is_control)
        {
            return Err(io::Error::other(
                "base_ref must be a nonempty commit/ref, not an option",
            ));
        }
        let mut command = git(&root);
        command.args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ]);
        let result =
            run_with_capture(command, 5000, 4096, CaptureMode::Prefix, cancel.clone()).await?;
        if result.exit_code != Some(0) || result.timed_out || result.cancelled {
            return Err(io::Error::other(format!(
                "cannot resolve base_ref: {}",
                result.stderr
            )));
        }
        let oid = result.stdout.trim();
        if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other("git returned an invalid commit id"));
        }
        Some(oid.to_owned())
    } else {
        None
    };
    let mut command = git(&root);
    command
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            "--relative",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ])
        .arg(format!("--unified={context}"));
    if args.staged.unwrap_or(false) {
        command.arg("--cached");
    }
    if let Some(base) = &base {
        command.arg(base);
    }
    command.arg("--").args(&pathspecs);
    let result = run_with_capture(
        command,
        15_000,
        max_bytes.saturating_add(65536),
        CaptureMode::Prefix,
        cancel.clone(),
    )
    .await?;
    if result.exit_code != Some(0) || result.timed_out || result.cancelled {
        return Err(io::Error::other(format!(
            "git diff failed (exit={:?}, timed_out={}, cancelled={}): {}",
            result.exit_code, result.timed_out, result.cancelled, result.stderr
        )));
    }
    const NOTE: &str = "[UNTRACKED] New untracked files are not included in git diff; use workspace_snapshot for status and batch_read for their contents.\n";
    let header = format!(
        "[GIT DIFF] staged={} context_lines={context}\n{NOTE}",
        args.staged.unwrap_or(false)
    );
    // Drop an incomplete last line before filtering a capture cut mid-token.
    let raw = if result.stdout_truncated {
        result.stdout.rsplit_once('\n').map_or("", |(head, _)| head)
    } else {
        &result.stdout
    };
    let visible_diff = hide_sensitive_diffs(raw, &root, redactor);
    let (mut body, redacted) = redactor.redact_diff(&visible_diff);
    let summary_deadline = (Instant::now() + Duration::from_secs(3)).min(deadline);
    let summary = if body.is_empty() {
        String::new()
    } else {
        symbol_summary::summarize(
            sandbox,
            &root,
            args.staged.unwrap_or_default(),
            base.as_deref(),
            &pathspecs,
            cancel,
            summary_deadline,
        )
        .await
    };
    let (summary, hits) = redactor.redact_counted(crate::redact::TextKind::Source, &summary);
    let redacted = redacted + hits;
    let summary = symbol_summary::bound(&summary, (max_bytes / 4).min(12 * 1024));
    if !result.stdout_truncated && header.len() + body.len() + summary.len() <= max_bytes {
        if body.is_empty() {
            body.push_str("(no tracked changes)\n");
        }
        return Ok((format!("{header}{body}{summary}"), redacted));
    }
    // Keep complete diff lines and reserve the location footer. Derive its path
    // after clipping, not from the original tail that the caller did not receive.
    let mut end = body
        .len()
        .min(max_bytes.saturating_sub(header.len() + summary.len()));
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    end = body[..end].rfind('\n').map_or(0, |at| at + 1);
    loop {
        let prefix = &body[..end];
        let (path, hunk) = truncation_location(prefix);
        let footer = format!(
            "\n[GIT_DIFF_TRUNCATION]\n{}\n",
            json!({
                "truncated": true,
                "path": path,
                "last_output_diff_line": prefix.lines().count(),
                "last_hunk": hunk,
                "remaining_diff_bytes": result.stdout_total_bytes.saturating_sub(
                    raw.split_inclusive('\n').take(prefix.lines().count()).map(str::len).sum::<usize>() as u64
                ),
                "hint": "repeat git_diff with this file path and a larger max_bytes",
            })
        );
        if header.len() + end + summary.len() + footer.len() <= max_bytes {
            return Ok((format!("{header}{prefix}{summary}{footer}"), redacted));
        }
        if end == 0 {
            return Err(io::Error::other(
                "max_bytes is too small for diff continuation metadata",
            ));
        }
        end = body[..end - 1].rfind('\n').map_or(0, |at| at + 1);
    }
}

fn hide_sensitive_diffs(raw: &str, root: &Path, redactor: &Redactor) -> String {
    if !redactor.blocks_sensitive_files() {
        return raw.to_owned();
    }
    let mut lines = String::with_capacity(raw.len());
    let mut offset = 0;
    let ends = raw
        .match_indices("\ndiff --git ")
        .map(|(at, _)| at + 1)
        .chain(std::iter::once(raw.len()));
    for end in ends {
        let chunk = &raw[offset..end];
        offset = end;
        let path = truncation_location(chunk).0;
        if redactor.is_sensitive_file(&root.join(path)) {
            lines.push_str("[sensitive file diff omitted]");
            lines.extend(std::iter::repeat_n(
                '\n',
                chunk.bytes().filter(|&b| b == b'\n').count(),
            ));
        } else {
            lines.push_str(chunk);
        }
    }
    lines
}

fn truncation_location(prefix: &str) -> (&str, Option<&str>) {
    let mut path = "(before first file header; increase max_bytes)";
    let mut hunk = None;
    for line in prefix.lines() {
        if let Some(header) = line.strip_prefix("diff --git ") {
            path = header;
            hunk = None;
        } else if let Some(file) = line
            .strip_prefix("--- a/")
            .or_else(|| line.strip_prefix("--- \"a/"))
            .or_else(|| line.strip_prefix("+++ b/"))
            .or_else(|| line.strip_prefix("+++ \"b/"))
        {
            path = file.trim_end_matches('"');
        } else if line.starts_with("@@ ") {
            hunk = Some(line);
        }
    }
    (path, hunk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_file_truncation_never_reports_the_previous_files_location() {
        let prefix = "diff --git a/old b/old\n--- a/old\n+++ b/old\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/deleted b/deleted\n--- a/deleted\n+++ /dev/null\n@@ -1,100 +0,0 @@\n-line\n";
        assert_eq!(
            truncation_location(prefix),
            ("deleted", Some("@@ -1,100 +0,0 @@"))
        );
        let prefix = "diff --git a/old b/old\n@@ -1 +1 @@\ndiff --git a/next b/next\n";
        assert_eq!(truncation_location(prefix), ("a/next b/next", None));
    }

    #[test]
    fn quoted_and_space_containing_paths_remain_identifiable() {
        assert_eq!(
            truncation_location("--- a/中文 name.ts\n+++ b/中文 name.ts\n"),
            ("中文 name.ts", None)
        );
        assert_eq!(
            truncation_location("--- \"a/tab\\tname.ts\"\n+++ \"b/tab\\tname.ts\"\n"),
            ("tab\\tname.ts", None)
        );
    }
}
