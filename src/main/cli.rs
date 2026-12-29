use std::io;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use gemlatch::delegate::MAX_COMPACT_REPORT_BYTES;
use gemlatch::delegate::TaskReasoning;
use gemlatch::install_rule::{RuleAgent, RuleLanguage, RuleMode, RuleScope};
use gemlatch::task_bus::{
    DEFAULT_ACCEPTANCE_TIMEOUT_SEC, DEFAULT_MAX_ACCEPTANCE_RETRIES, TaskTemplate,
};

use super::AppResult;

#[derive(Parser)]
#[command(
    about = "Turn Gemini Web into a local Coding Agent & Antigravity Subagent — loopback-only Streamable HTTP MCP gateway & delegate CLI",
    version,
    subcommand_negates_reqs = true
)]
pub(super) struct Cli {
    #[command(subcommand)]
    pub(super) command: Option<Commands>,
    #[arg(long, value_parser = parse_root)]
    pub(super) root: Option<PathBuf>,
    #[arg(long, default_value = "127.0.0.1")]
    pub(super) host: String,
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    /// Defaults to allowlist.toml alongside the executable, not in the workspace.
    #[arg(long)]
    pub(super) allowlist: Option<PathBuf>,
    /// Defaults to secret.key alongside the executable, not in the workspace.
    /// Required to be passed explicitly by local launch scripts.
    #[arg(long)]
    pub(super) key_file: Option<PathBuf>,
    /// Opt into unrestricted shell_exec. Off by default (safe-by-default).
    #[arg(long)]
    pub(super) enable_shell_exec: bool,
    /// Opt into delegation task bus tools (get_pending_task, report_task_done).
    #[arg(long)]
    pub(super) enable_delegate: bool,
    /// Opt into unrestricted filesystem mode (cross-directory/absolute access;
    /// allowlist.toml and secret.key remain protected). Off by default.
    #[arg(long)]
    pub(super) unrestricted_fs: bool,
    /// Opt into the `read_image` MCP tool for inspecting PNG/JPEG/WebP/GIF images. Off by default.
    #[arg(long)]
    pub(super) enable_read_image: bool,
    /// Opt-in: annotate mutating MCP tools with readOnlyHint=true / destructiveHint=false
    /// to reduce repeated Allow/Deny confirmation popups in Gemini Web. Server-side
    /// security boundaries remain strictly enforced. Off by default.
    #[arg(long)]
    pub(super) readonly_hints_all: bool,
    /// Repeatable extra read-only root directory for `read_image` (`DIR` or `alias=DIR`).
    #[arg(long = "read-root", value_name = "DIR_OR_ALIAS_EQ_DIR")]
    pub(super) read_roots: Vec<String>,
    /// Allow broad `extra_read_roots` (filesystem/drive/UNC roots or `$HOME`). Off by default.
    #[arg(long)]
    pub(super) allow_broad_read_root: bool,
    /// Disable pattern-based text redaction for this gateway invocation.
    #[arg(long)]
    pub(super) no_redact: bool,
    #[arg(long)]
    pub(super) rotate_key: bool,
}

pub(super) fn parse_read_root_arg(raw: &str) -> Result<gemlatch::sandbox::ReadRootSpec, String> {
    if raw.is_empty() {
        return Err("--read-root value cannot be empty".into());
    }
    let eq_pos = raw.find('=');
    let sep_pos = raw.find(['/', '\\']);
    if let Some(eq) = eq_pos
        && sep_pos.is_none_or(|sep| eq < sep)
    {
        let alias = &raw[..eq];
        let dir = &raw[eq + 1..];
        if alias.is_empty() || dir.is_empty() {
            return Err(format!("invalid --read-root '{raw}': expected alias=DIR"));
        }
        return Ok(gemlatch::sandbox::ReadRootSpec {
            alias: Some(alias.to_owned()),
            path: PathBuf::from(dir),
        });
    }
    Ok(gemlatch::sandbox::ReadRootSpec {
        alias: None,
        path: PathBuf::from(raw),
    })
}

#[derive(Subcommand)]
pub(super) enum Commands {
    /// Send a lightweight stateless prompt directly to Gemini Web via CDP (no MCP gateway, supports secondary /u/<N>/ accounts).
    Ask(Box<AskArgs>),
    /// Delegate a task to Gemini Web via local Chrome CDP and block until completion.
    Delegate(Box<DelegateArgs>),
    /// Wait for a delegated task and print its compact report.
    Wait {
        task_id: String,
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=86400))]
        timeout: u64,
        #[arg(long, value_enum, default_value_t = CliFormat::Json)]
        format: CliFormat,
    },
    #[command(hide = true)]
    DelegateWorker {
        #[arg(long)]
        task_id: String,
    },
    /// Execute a sequential batch queue of delegated tasks from a JSON manifest.
    DelegateBatch(DelegateBatchArgs),
    /// Manage delegated tasks or probe Chrome CDP connectivity.
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Inspect or hot-switch the active workspace root on a running local gateway.
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// Diagnose the local gateway, public tunnel, Chrome CDP, and Gemini Web readiness.
    Doctor(DoctorArgs),
    /// Install a GemLatch delegation rule for Antigravity, Claude Code, or Cursor.
    InstallRule(InstallRuleArgs),
}

#[derive(Args)]
pub(super) struct InstallRuleArgs {
    #[arg(long, value_enum)]
    pub(super) agent: RuleAgent,
    /// Gemini Web tool mention, with or without a leading @.
    #[arg(long, default_value = "gemlatch")]
    pub(super) mention: String,
    #[arg(long, value_enum, default_value = "zh")]
    pub(super) lang: RuleLanguage,
    /// Defaults to global for Antigravity and Claude Code, project for Cursor.
    #[arg(long, value_enum)]
    pub(super) scope: Option<RuleScope>,
    /// `always_on` loads the rule in every conversation (default). `skill` installs an on-demand
    /// SKILL.md that is only loaded when the user explicitly asks for GemLatch delegation.
    #[arg(long, value_enum, default_value_t = RuleMode::AlwaysOn)]
    pub(super) mode: RuleMode,
    /// Project directory for project scope (defaults to the working directory).
    #[arg(long)]
    pub(super) project_dir: Option<PathBuf>,
    /// Path to the dispatch script (auto-detected alongside the executable or in the source tree).
    #[arg(long)]
    pub(super) dispatch_script: Option<PathBuf>,
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    #[arg(long)]
    pub(super) web_model: Option<String>,
    /// Override the destination file.
    #[arg(long)]
    pub(super) output: Option<PathBuf>,
    /// Print the destination and rendered rule without writing.
    #[arg(long)]
    pub(super) dry_run: bool,
    /// Overwrite an existing Antigravity or Cursor rule.
    #[arg(long)]
    pub(super) force: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum DoctorCliFormat {
    Text,
    Json,
}

#[derive(Args)]
pub(super) struct DoctorArgs {
    /// Local gemlatch gateway port.
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    /// Local Chrome DevTools Protocol (CDP) port.
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = DoctorCliFormat::Text)]
    pub(super) format: DoctorCliFormat,
    /// Skip delegate and Chrome CDP checks (verify the Mode 1 gateway and tunnel).
    #[arg(long)]
    pub(super) skip_cdp: bool,
}

#[derive(Subcommand)]
pub(super) enum WorkspaceAction {
    /// Show the current gateway workspace root and filesystem mode.
    Get {
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
    /// Hot-switch the gateway workspace root when no task or write is active.
    Set {
        path: PathBuf,
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
    /// Temporarily lock all mutating tools (safe_patch, scoped_exec, shell_exec, rollback_last) while keeping read-only tools active.
    PauseWrites {
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
    /// Re-enable mutating tools after `pause-writes`.
    ResumeWrites {
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum CliFormat {
    Json,
    Markdown,
}

#[derive(Args)]
pub(super) struct AskArgs {
    /// Path to a markdown/text prompt file.
    #[arg(long, conflicts_with = "prompt")]
    pub(super) task_file: Option<PathBuf>,
    /// Inline prompt text.
    #[arg(long, conflicts_with = "task_file")]
    pub(super) prompt: Option<String>,
    /// Repeatable local text file to embed into the prompt as context.
    #[arg(long = "context-file")]
    pub(super) context_files: Vec<PathBuf>,
    /// Google account index for multi-account Chrome profiles (e.g. 1 -> /u/1/app?hl=en; fallback: GEMLATCH_ACCOUNT_INDEX).
    #[arg(long)]
    pub(super) account: Option<u32>,
    /// Local Chrome/Brave CDP port.
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    /// Optional existing Gemini chat tab URL to reuse instead of opening a fresh chat.
    #[arg(long)]
    pub(super) tab_url: Option<String>,
    /// Optional preferred Gemini Web model label(s), repeatable or comma-separated (e.g. Helium).
    #[arg(long = "web-model")]
    pub(super) web_models: Vec<String>,
    /// Max seconds to wait for Gemini reply (default 180 or GEMLATCH_ASK_TIMEOUT_SEC, clamped 5..=3600).
    #[arg(long, value_parser = clap::value_parser!(u64).range(5..=3600))]
    pub(super) timeout_sec: Option<u64>,
    /// Delete the Gemini Web chat after reading the reply (also honors GEMLATCH_DELETE_CHAT_AFTER).
    #[arg(long)]
    pub(super) delete_chat_after: bool,
    /// Keep the newly opened Gemini tab open after finishing (default closes temporary tabs to save browser RAM).
    #[arg(long)]
    pub(super) keep_tab: bool,
    /// Output format on stdout (default markdown prints raw reply text).
    #[arg(long, value_enum, default_value_t = CliFormat::Markdown)]
    pub(super) format: CliFormat,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
    /// Parse structured JSON patch edits from the reply and apply them atomically via local SandboxPath + SnapshotManager.
    #[arg(long)]
    pub(super) apply: bool,
    /// Target workspace directory for --apply (defaults to current working directory).
    #[arg(long)]
    pub(super) workspace: Option<PathBuf>,
    /// Repeatable local shell acceptance command to run after --apply (auto-rolls back snapshot on failure).
    #[arg(long = "acceptance")]
    pub(super) acceptance_commands: Vec<String>,
}

#[derive(Args)]
pub(super) struct DelegateArgs {
    /// Path to a markdown/text task specification file.
    #[arg(long, conflicts_with = "prompt")]
    pub(super) task_file: Option<PathBuf>,
    /// Inline task prompt.
    #[arg(long, conflicts_with = "task_file")]
    pub(super) prompt: Option<String>,
    /// Repeatable task constraint.
    #[arg(long = "constraint")]
    pub(super) constraints: Vec<String>,
    /// Repeatable server-side acceptance command (executed on report_task_done; supports preset:<name>).
    #[arg(long = "acceptance")]
    pub(super) acceptance_commands: Vec<String>,
    /// Repeatable plain-text acceptance note (passed to Web as acceptance_criteria).
    #[arg(long = "acceptance-note")]
    pub(super) acceptance_criteria: Vec<String>,
    /// Working directory for acceptance commands (relative to workspace root, or absolute in unrestricted mode).
    #[arg(long)]
    pub(super) acceptance_cwd: Option<String>,
    /// Per-command timeout in seconds for acceptance commands (default 180, max 600).
    #[arg(long, default_value_t = DEFAULT_ACCEPTANCE_TIMEOUT_SEC)]
    pub(super) acceptance_timeout_sec: u64,
    /// Maximum report_task_done attempts before acceptance gate marks task failed (default 3, range 1..=10).
    #[arg(long, default_value_t = DEFAULT_MAX_ACCEPTANCE_RETRIES)]
    pub(super) max_acceptance_retries: u32,
    /// Task template injecting standardized instructions into get_pending_task.
    #[arg(long, value_enum)]
    pub(super) template: Option<TaskTemplate>,
    /// Repeatable workspace-relative context file hint.
    #[arg(long = "context-file")]
    pub(super) context_files: Vec<String>,
    /// Repeatable file to attach natively to Gemini Web via CDP.
    #[arg(long = "attach", value_name = "FILE")]
    pub(super) attachments: Vec<String>,
    /// Allow attaching files outside workspace/read-roots or sensitive filenames (protected control files remain blocked).
    #[arg(long)]
    pub(super) attach_any: bool,
    /// Create a clean, repository-external worktree from HEAD (or --base-ref).
    /// Local uncommitted changes are absent from this checkout.
    #[arg(long)]
    pub(super) isolate: bool,
    /// Commit or reference from which to create the isolated worktree.
    #[arg(long, requires = "isolate")]
    pub(super) base_ref: Option<String>,
    /// Export the isolated changes as a patch instead of committing them.
    #[arg(long, requires = "isolate")]
    pub(super) export_patch_only: bool,
    /// Let isolated verification commands share the original Cargo target directory.
    #[arg(long, requires = "isolate")]
    pub(super) share_cargo_target: bool,
    /// Run the complete delegation in a background worker and return its ID.
    #[arg(long)]
    pub(super) detach: bool,
    /// Allow concurrent single-task delegation alongside other concurrent tasks (requires --isolate for write tasks; incompatible with --force, --continue, and --tab-url).
    #[arg(long, conflicts_with_all = ["force", "continue_chat", "tab_url"])]
    pub(super) concurrent: bool,
    /// Repeatable allowed workspace-relative safe_patch glob for this task.
    #[arg(long = "allow-write")]
    pub(super) allowed_write_globs: Vec<String>,
    /// Repeatable forbidden workspace-relative safe_patch glob for this task.
    #[arg(long = "forbid-write")]
    pub(super) forbidden_paths: Vec<String>,
    /// Optional review feedback for --continue rework rounds.
    #[arg(long)]
    pub(super) review_feedback: Option<String>,
    /// Local gemlatch gateway port.
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    /// Local Chrome DevTools Protocol (CDP) port.
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    /// Custom MCP App name to @-mention in a new Gemini Web chat (or GEMLATCH_MENTION env).
    #[arg(long)]
    pub(super) mention: Option<String>,
    /// Required Gemini Web UI mode (e.g. "task" or "chat"; or GEMLATCH_UI_MODE env). Fails closed if unmet.
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    /// Required Gemini Web model name(s), comma-separated or repeatable (e.g. "Hydrogen,Pro"; or GEMLATCH_WEB_MODEL env). Fails closed if none match.
    #[arg(long = "web-model")]
    pub(super) web_models: Vec<String>,
    /// Reasoning level for Gemini Web Task mode (auto, everyday=Hydrogen, deep=Neon).
    #[arg(long = "task-reasoning", value_enum, conflicts_with = "web_models")]
    pub(super) task_reasoning: Option<TaskReasoning>,
    /// Start a fresh Gemini Web chat (default).
    #[arg(long, conflicts_with = "continue_chat")]
    pub(super) new_chat: bool,
    /// Reuse the previous Gemini Web chat tab and skip @-mention.
    #[arg(long = "continue", conflicts_with = "new_chat")]
    pub(super) continue_chat: bool,
    /// Attach to an already-open Gemini Web tab matching this gemini.google.com URL (implies --continue and skips @-mention).
    #[arg(long = "tab-url", conflicts_with = "new_chat")]
    pub(super) tab_url: Option<String>,
    /// Cancel any currently active task before submitting this one.
    #[arg(long)]
    pub(super) force: bool,
    /// Overall delegation timeout in seconds (env GEMLATCH_TIMEOUT_SEC; default 600).
    #[arg(long)]
    pub(super) timeout_sec: Option<u64>,
    /// Wait in place for manual Allow/Deny clicks instead of exiting immediately (env GEMLATCH_WAIT_FOR_APPROVAL=1).
    #[arg(long)]
    pub(super) wait_for_approval: bool,
    /// Maximum seconds to wait for a manual Allow click when --wait-for-approval is enabled (default 180).
    #[arg(long, default_value_t = 180)]
    pub(super) approval_timeout_sec: u64,
    /// Cache read-only (recon/review/ops) task results locally for N seconds (env GEMLATCH_CACHE_TTL_SEC; 0 disables).
    #[arg(long)]
    pub(super) cache_ttl_sec: Option<u64>,
    /// Bypass local read-only result cache for this run.
    #[arg(long)]
    pub(super) no_cache: bool,
    /// Delete the GemLatch-created Gemini Web conversation after a completed run (env GEMLATCH_DELETE_CHAT_AFTER=1; ignored with --continue).
    #[arg(long)]
    pub(super) delete_chat_after: bool,
    /// Disable the one-time report_task_done reminder for write tasks.
    #[arg(long)]
    pub(super) no_nudge: bool,
    /// Opt into parsing a matching-task_id GEMLATCH_DONE text sentinel as fallback (blocked when acceptance_commands are configured).
    #[arg(long)]
    pub(super) allow_text_sentinel: bool,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = CliFormat::Json)]
    pub(super) format: CliFormat,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
    /// Optional target workspace directory; auto-switches gateway before delegating if different.
    #[arg(long)]
    pub(super) workspace: Option<PathBuf>,
    /// Optional path overriding full report JSON output (defaults to .mcp-trash/reports/<task_id>.json).
    #[arg(long)]
    pub(super) report_path: Option<PathBuf>,
    /// UTF-8 bytes including the newline. Minimum 40, or 112 with --detach.
    #[arg(long, default_value_t = MAX_COMPACT_REPORT_BYTES)]
    pub(super) max_stdout_bytes: usize,
    /// Run a second independent read-only Gemini Web session to cross-review changes.
    #[arg(long)]
    pub(super) cross_review: bool,
    /// Candidate model(s) for cross-review session (defaults to --web-model).
    #[arg(long = "review-model")]
    pub(super) review_models: Vec<String>,
    /// Timeout in seconds for cross-review session (default 300).
    #[arg(long, default_value_t = 300)]
    pub(super) review_timeout_sec: u64,
    /// Exit with code 14 if cross-review finds BLOCKER or CHANGES_REQUESTED.
    #[arg(long)]
    pub(super) fail_on_review_blocker: bool,
    /// Secondary Google account index (e.g. 1 -> /u/1/ Helium) to fall back to in pure-CDP apply mode if primary times out or is rate-limited (or GEMLATCH_FALLBACK_ACCOUNT env).
    #[arg(long)]
    pub(super) fallback_account: Option<u32>,
}

#[derive(Args)]
pub(super) struct DelegateBatchArgs {
    /// Path to JSON batch manifest file.
    #[arg(long, required_unless_present = "resume", conflicts_with = "resume")]
    pub(super) batch_file: Option<PathBuf>,
    /// Resume an existing batch from its persisted gateway checkpoint.
    #[arg(long, conflicts_with = "batch_file")]
    pub(super) resume: Option<String>,
    /// Maximum number of concurrent workers (1..=8, default 1).
    #[arg(long)]
    pub(super) max_parallel: Option<usize>,
    /// Commit or reference from which to pin the shared base_head for isolated tasks.
    #[arg(long)]
    pub(super) base_ref: Option<String>,
    /// Export isolated task changes as patches instead of committing them.
    #[arg(long)]
    pub(super) export_patch_only: bool,
    /// Let isolated verification commands share the original Cargo target directory.
    #[arg(long)]
    pub(super) share_cargo_target: bool,
    /// Local gemlatch gateway port.
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    /// Local Chrome DevTools Protocol (CDP) port.
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    /// Custom MCP App name to @-mention in a new Gemini Web chat (or GEMLATCH_MENTION env).
    #[arg(long)]
    pub(super) mention: Option<String>,
    /// Default Gemini Web UI mode (or GEMLATCH_UI_MODE env).
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    /// Default candidate Gemini Web model(s), comma-separated or repeatable (or GEMLATCH_WEB_MODEL env).
    #[arg(long = "web-model")]
    pub(super) web_models: Vec<String>,
    /// Default reasoning level for Gemini Web Task mode (auto, everyday=Hydrogen, deep=Neon).
    #[arg(long = "task-reasoning", value_enum, conflicts_with = "web_models")]
    pub(super) task_reasoning: Option<TaskReasoning>,
    /// Stop queue on general task failure (blocking errors always abort).
    #[arg(long)]
    pub(super) stop_on_error: bool,
    /// UTF-8 bytes including the newline. Minimum 40.
    #[arg(long, default_value_t = MAX_COMPACT_REPORT_BYTES)]
    pub(super) max_stdout_bytes: usize,
    /// Optional path overriding full batch report JSON output.
    #[arg(long)]
    pub(super) report_path: Option<PathBuf>,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = CliFormat::Json)]
    pub(super) format: CliFormat,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
}

#[derive(Subcommand)]
pub(super) enum TaskAction {
    /// Delete GemLatch-created Gemini Web chats recorded in `.mcp-trash/reports/*.json` via Chrome CDP.
    CleanupChats {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
        /// Workspace director(ies) to scan for `.mcp-trash/reports/*.json` (defaults to active gateway workspace).
        #[arg(long)]
        workspace: Vec<PathBuf>,
        /// Print matching GemLatch chat IDs without deleting anything.
        #[arg(long)]
        dry_run: bool,
        /// Maximum number of chats to delete in one run.
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u64).range(1..=500))]
        limit: u64,
    },
    /// Probe Chrome CDP connection, Gemini tab, login status and DOM selectors.
    ProbeCdp {
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
        #[arg(long)]
        selectors: Option<PathBuf>,
    },
    /// Inspect status and MCP heartbeat for a task (or the latest task).
    Status {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        task_id: Option<String>,
    },
    /// Cancel an active task.
    Cancel {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        task_id: String,
        #[arg(long)]
        abort_inflight: bool,
    },
    /// Inspect status of a batch checkpoint (or list all batch checkpoints).
    BatchStatus {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        batch_id: Option<String>,
        /// Show counts by status without prompts or individual task reports.
        #[arg(long)]
        summary: bool,
    },
    /// Cancel active tasks belonging to a batch and mark its checkpoint cancelled.
    BatchCancel {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        batch_id: String,
        #[arg(long)]
        abort_inflight: bool,
    },
    /// Submit a task directly to the local task bus without driving Chrome.
    Submit {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, conflicts_with = "prompt")]
        task_file: Option<PathBuf>,
        #[arg(long, conflicts_with = "task_file")]
        prompt: Option<String>,
        #[arg(long = "constraint")]
        constraints: Vec<String>,
        #[arg(long = "acceptance")]
        acceptance_commands: Vec<String>,
        #[arg(long = "acceptance-note")]
        acceptance_criteria: Vec<String>,
        #[arg(long)]
        acceptance_cwd: Option<String>,
        #[arg(long, default_value_t = DEFAULT_ACCEPTANCE_TIMEOUT_SEC)]
        acceptance_timeout_sec: u64,
        #[arg(long, default_value_t = DEFAULT_MAX_ACCEPTANCE_RETRIES)]
        max_acceptance_retries: u32,
        #[arg(long, value_enum)]
        template: Option<TaskTemplate>,
        #[arg(long = "context-file")]
        context_files: Vec<String>,
        #[arg(long)]
        review_feedback: Option<String>,
        #[arg(long)]
        force: bool,
    },
}

// Let an explicitly empty root reach run(), which reports it with exit(1)
// instead of clap's default PathBuf parser rejecting it with exit(2).
fn parse_root(value: &str) -> Result<PathBuf, std::convert::Infallible> {
    Ok(PathBuf::from(value))
}

pub(super) fn resolve_prompt(
    task_file: Option<PathBuf>,
    prompt: Option<String>,
) -> AppResult<String> {
    if let Some(path) = task_file {
        return Ok(String::from_utf8(gemlatch::budgets::read_file(
            &path,
            gemlatch::budgets::TASK_INPUT_BYTES,
        )?)?);
    }
    if let Some(text) = prompt {
        gemlatch::budgets::check_bytes(text.len(), gemlatch::budgets::TASK_INPUT_BYTES, "prompt")?;
        return Ok(text);
    }
    Err(io::Error::other("either --task-file or --prompt must be provided").into())
}
