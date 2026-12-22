use schemars::JsonSchema;
use serde::Deserialize;

use crate::shell::Shell;
use crate::task_bus::ReportStatus;
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSnapshotArgs {
    pub subpath: Option<String>,
    pub depth: Option<u8>,
    pub max_entries: Option<usize>,
    /// Include a bounded read-only Git, manifest, and CI preflight summary.
    pub include_preflight: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeOutlineArgs {
    pub subpath: Option<String>,
    pub max_files: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeSearchArgs {
    pub pattern: String,
    pub subpath: Option<String>,
    pub glob: Option<String>,
    pub context: Option<u8>,
    pub max_hits: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeContextArgs {
    /// Explicit regular-expression anchors. Natural-language questions are
    /// intentionally not accepted because they cannot be searched
    /// deterministically.
    pub patterns: Option<Vec<String>>,
    /// Explicit symbol names to locate in supported language outlines
    /// (Rust, TypeScript/TSX, Python, Go, C/C++).
    pub symbols: Option<Vec<String>>,
    /// Optional workspace-relative files or directories. A path may carry a
    /// fragment anchor such as `src/auth.rs:18-72` or
    /// `src/auth.rs#authenticate`.
    pub paths: Option<Vec<String>>,
    pub subpath: Option<String>,
    pub include: Option<Vec<String>>,
    pub max_bytes: Option<usize>,
    pub cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadItem {
    pub path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchReadArgs {
    pub items: Vec<ReadItem>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadImageArgs {
    pub path: String,
    /// Maximum image bytes to read (default 2 MiB, hard cap 8 MiB).
    pub max_bytes: Option<usize>,
    /// Run local offline OCR (`tesseract`) and append redacted text to the response
    /// (useful for clients like Gemini Web that strip MCP image blocks). Defaults to false
    /// unless `GEMLATCH_AUTO_OCR=1` is set.
    #[serde(default)]
    pub ocr: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PatchEdit {
    pub path: String,
    pub old_str: String,
    pub new_str: String,
    pub expect: Option<usize>,
    /// SHA-256 of the original on-disk bytes, as an 8–64 digit hexadecimal prefix.
    pub expected_sha256: Option<String>,
    /// Set to true to create a brand-new file (requires empty `old_str`, omitted `expect`, and a non-existent target path).
    #[serde(default)]
    pub create: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SafePatchArgs {
    pub edits: Vec<PatchEdit>,
    pub verify: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScopedExecArgs {
    pub preset: String,
    pub args: Option<Vec<String>>,
    pub timeout_ms: Option<u64>,
    /// Compact noisy build/test output (cargo/pytest/go/jest/tsc) by folding passing/progress
    /// lines while preserving errors and summaries. Defaults to true.
    #[serde(default)]
    pub compact: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellExecArgs {
    /// Unrestricted shell code, not confined to the workspace by the OS.
    pub command: String,
    /// Relative working directory, default workspace root.
    pub subpath: Option<String>,
    #[cfg_attr(windows, doc = "powershell (default), cmd, or sh.")]
    #[cfg_attr(not(windows), doc = "sh (default) or powershell (requires pwsh).")]
    pub shell: Option<Shell>,
    /// Default 60000; values above 300000 are capped; zero is rejected.
    pub timeout_ms: Option<u64>,
    /// Compact noisy build/test output in stdout/stderr by folding passing/progress lines
    /// while preserving errors and summaries. Defaults to false.
    #[serde(default)]
    pub compact: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RollbackLastArgs {
    pub snapshot_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetPendingTaskArgs {
    /// Optional task ID; for example `task_id="task_20261215_000001_aabbcc"`. Omit to retrieve the active pending task.
    pub task_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportTaskDoneArgs {
    /// Delegated task ID, for example `task_id="task_20261215_000001_aabbcc"`.
    pub task_id: String,
    /// One-based acceptance attempt. Repeat the same number to retrieve its result. Defaults to 1.
    pub acceptance_attempt: Option<u32>,
    /// "completed" | "failed" | "needs_input"
    pub status: ReportStatus,
    /// Concise summary of results (truncated safely at 8 KiB).
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    /// Verification commands/results performed (e.g. cargo check / cargo test).
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchSubmitArgs {
    /// Inline batch manifest object. Supply task prompts directly; task_file and
    /// non-@ attachments are rejected by this MCP submission path.
    pub manifest: serde_json::Value,
    /// Override manifest.max_parallel (1..=8).
    pub max_parallel: Option<usize>,
    /// Override the manifest base_ref used to pin isolated task worktrees.
    pub base_ref: Option<String>,
    /// Stop launching independent work after a non-blocking task failure.
    pub stop_on_error: Option<bool>,
    /// Local Chrome DevTools Protocol port for the background scheduler (default 9222).
    pub cdp_port: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchStatusArgs {
    /// Batch ID returned by batch_submit.
    pub batch_id: String,
    /// Include bounded summaries and artifact paths for finished tasks (default true).
    pub include_results: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchWaitArgs {
    /// Batch ID returned by batch_submit.
    pub batch_id: String,
    /// Omit on the first call. Pass the returned token on later calls to wait for the next state change.
    pub after_token: Option<String>,
    /// Maximum long-poll duration, capped at 14000 ms so result collection stays below the MCP tool deadline.
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchCancelArgs {
    /// Batch ID to cancel.
    pub batch_id: String,
    /// Also cancel in-flight MCP tool executions belonging to the batch.
    pub abort_inflight: Option<bool>,
}
