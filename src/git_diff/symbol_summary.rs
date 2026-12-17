use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use tokio::process::Command;
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use crate::process::{CaptureMode, run_with_capture};
use crate::sandbox::SandboxPath;
use crate::symbols;

use super::git;

const MAX_FILES: usize = 20;
const MAX_BYTES: usize = 256 * 1024;
const SKIPPED: &str = "\n[SYMBOL SUMMARY skipped: budget exceeded]\n";

pub(crate) async fn summarize_task(
    sandbox: &SandboxPath,
    base: Option<&str>,
    cancel: CancellationToken,
) -> String {
    if !sandbox
        .root()
        .ancestors()
        .any(|parent| parent.join(".git").exists())
    {
        return String::new();
    }
    let base =
        base.filter(|s| (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let paths = [
        ":(literal).".into(),
        ":(exclude,glob)**/.mcp-trash/**".into(),
        ":(exclude,glob)**/target/**".into(),
        ":(exclude,glob)**/node_modules/**".into(),
    ];
    summarize(
        sandbox,
        sandbox.root(),
        false,
        base,
        &paths,
        cancel,
        Instant::now() + Duration::from_secs(3),
    )
    .await
}

pub(super) async fn summarize(
    sandbox: &SandboxPath,
    root: &Path,
    staged: bool,
    base: Option<&str>,
    pathspecs: &[String],
    cancel: CancellationToken,
    deadline: Instant,
) -> String {
    let collect = async {
        let mut raw = git(root);
        raw.args([
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--relative",
            "--abbrev=64",
        ]);
        if staged {
            raw.arg("--cached");
        }
        if let Some(base) = base {
            raw.arg(base);
        }
        raw.arg("--").args(pathspecs);
        let raw = read_git(raw, 128 * 1024, deadline, cancel.clone()).await?;
        let records = raw
            .strip_suffix('\0')
            .unwrap_or(&raw)
            .split('\0')
            .collect::<Vec<_>>();
        if raw.is_empty() || !records.len().is_multiple_of(2) {
            return Ok(String::new());
        }
        let files = records
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|entry| symbols::supported(Path::new(entry[1])))
            .collect::<Vec<_>>();
        if files.len() > MAX_FILES {
            return Err(());
        }
        let mut sources = Vec::new();
        for file in files {
            let fields = file[0].split_ascii_whitespace().collect::<Vec<_>>();
            if fields.len() != 5 {
                continue;
            }
            let path = Path::new(file[1]);
            if !path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
                || path.starts_with(".git")
                || path.starts_with(".mcp-trash")
                || crate::sandbox::is_sensitive_filename(path)
                || sandbox.is_protected(&root.join(path))
            {
                continue;
            }
            let old = read_blob(
                root,
                fields[0].trim_start_matches(':'),
                fields[2],
                deadline,
                cancel.clone(),
            )
            .await?;
            let current =
                if !staged && fields[4] != "D" && zero_hash(fields[3]) && is_text_mode(fields[1]) {
                    match sandbox.resolve_existing_in_root(root.join(path)) {
                        Ok(path) if path.is_file() => {
                            tokio::task::spawn_blocking(move || read_worktree(&path))
                                .await
                                .map_err(|_| ())??
                        }
                        _ => String::new(),
                    }
                } else {
                    read_blob(root, fields[1], fields[3], deadline, cancel.clone()).await?
                };
            sources.push((path.to_path_buf(), old, current));
        }
        tokio::task::spawn_blocking(move || compare(sources, deadline))
            .await
            .map_err(|_| ())?
    };
    let timeout_cancel = cancel.clone();
    match tokio::time::timeout_at(deadline, collect).await {
        Ok(Ok(summary)) => summary,
        _ => {
            // Individual child processes have the same deadline; a dropped
            // summary never extends the text tool's overall response budget.
            if timeout_cancel.is_cancelled() {
                String::new()
            } else {
                SKIPPED.to_owned()
            }
        }
    }
}

fn compare(sources: Vec<(PathBuf, String, String)>, deadline: Instant) -> Result<String, ()> {
    let mut summary = String::new();
    for (path, old, new) in sources {
        if Instant::now() >= deadline {
            return Err(());
        }
        let before = symbols::extract(&path, &old);
        let after = symbols::extract(&path, &new);
        let (Some(before), Some(after)) = (before, after) else {
            summary.push_str(&format!(
                "{} [symbol summary unavailable: Rust parse error]\n",
                path.display()
            ));
            continue;
        };
        for line in symbols::changes(before, after) {
            if summary.len() + line.len() > 128 * 1024 {
                return Err(());
            }
            summary.push_str(&format!("{} {line}\n", path.display()));
        }
    }
    if summary.is_empty() {
        Ok(summary)
    } else {
        Ok(format!("\n[SYMBOL SUMMARY]\n{summary}"))
    }
}

fn zero_hash(oid: &str) -> bool {
    !oid.is_empty() && oid.bytes().all(|b| b == b'0')
}

fn is_text_mode(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

async fn read_blob(
    root: &Path,
    mode: &str,
    oid: &str,
    deadline: Instant,
    cancel: CancellationToken,
) -> Result<String, ()> {
    if !is_text_mode(mode) || zero_hash(oid) {
        return Ok(String::new());
    }
    if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(());
    }
    let mut cmd = git(root);
    cmd.args(["cat-file", "blob", oid]);
    read_git(cmd, MAX_BYTES, deadline, cancel).await
}

async fn read_git(
    cmd: Command,
    limit: usize,
    deadline: Instant,
    cancel: CancellationToken,
) -> Result<String, ()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() || cancel.is_cancelled() {
        return Err(());
    }
    let result = run_with_capture(
        cmd,
        remaining.as_millis().max(1) as u64,
        limit,
        CaptureMode::Prefix,
        cancel,
    )
    .await
    .map_err(|_| ())?;
    if result.stdout_truncated || result.exit_code != Some(0) {
        return Err(());
    }
    Ok(result.stdout)
}

fn read_worktree(path: &Path) -> Result<String, ()> {
    let mut bytes = Vec::new();
    let file = File::open(path).map_err(|_| ())?;
    if file.metadata().map_err(|_| ())?.len() > MAX_BYTES as u64 {
        return Err(());
    }
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() > MAX_BYTES {
        return Err(());
    }
    Ok(String::from_utf8(bytes).unwrap_or_default())
}

pub(super) fn bound(summary: &str, budget: usize) -> String {
    if summary.len() <= budget {
        return summary.to_owned();
    }
    let notice = "[SYMBOL SUMMARY output limited]\n";
    let mut text = String::new();
    for line in summary.split_inclusive('\n') {
        if text.len() + line.len() + notice.len() > budget {
            break;
        }
        text.push_str(line);
    }
    text.push_str(notice);
    text
}
