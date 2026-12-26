use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, model::*, service::RequestContext};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

use crate::exec::AllowlistExecutor;
pub use crate::git_diff::GitDiffArgs;
use crate::guard::{ExecutionGuard, HARD_TIMEOUT_MS};
use crate::redact::Redactor;
use crate::sandbox::{ReadRoot, ReadRootSpec, SandboxPath};
use crate::snapshot::SnapshotManager;
use crate::state::WorkspaceLedger;
use crate::task_bus::{ReportStatus, TaskBus};
use crate::write_fence::WriteFence;

mod args;
mod batch_tools;
mod exec_delegate;
mod helpers;
mod patch;
mod read;
#[cfg(test)]
mod tests;

pub use args::*;
pub(crate) use helpers::{reject_reserved, reject_reserved_with_mode};
pub const TOOL_RESPONSE_BYTES: usize = 96 * 1024;
const MUTATION_RESPONSE_BYTES: usize = 32 * 1024;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const TRUNCATED: &str =
    "\n[output truncated at configured byte limit; narrow the requested range/subpath]";
const EXCLUDED: &[&str] = &[".git", ".mcp-trash", "target", "node_modules"];
type ToolError = Box<dyn std::error::Error + Send + Sync>;
type ToolResult<T> = Result<T, ToolError>;

#[cfg(windows)]
pub const SERVER_INSTRUCTIONS: &str = "This MCP server provides path-checked tools for a local Rust/TypeScript workspace. Start with code_context (for deterministic symbols/matches/fragments in one call), workspace_snapshot, or code_outline, then code_search and batch_read. Follow BATCH_READ_TRUNCATION JSON remaining line ranges for continuation; read-only output defaults to 96 KiB (configurable). Use git_diff for full per-file working-tree/staged/base-ref patches. Combine edits into safe_patch with verify='cargo_check' for Rust; rollback_last only undoes snapshotted patches, NOT commands. scoped_exec remains a no-shell allowlist. shell_exec is unrestricted OS shell access (PowerShell default, cmd optional), not a sandbox: obtain approval, avoid secrets in commands (logged locally), and inspect exit_code/timed_out/cancelled and the retained output tail.";

#[cfg(not(windows))]
pub const SERVER_INSTRUCTIONS: &str = "This MCP server provides path-checked tools for a local Rust/TypeScript workspace. Start with code_context (for deterministic symbols/matches/fragments in one call), workspace_snapshot, or code_outline, then code_search and batch_read. Follow BATCH_READ_TRUNCATION JSON remaining line ranges for continuation; read-only output defaults to 96 KiB (configurable). Use git_diff for full per-file working-tree/staged/base-ref patches. Combine edits into safe_patch with verify='cargo_check' for Rust; rollback_last only undoes snapshotted patches, NOT commands. scoped_exec remains a no-shell allowlist. shell_exec is unrestricted OS shell access (Linux/Unix: sh default, powershell via pwsh optional), not a sandbox: obtain approval, avoid secrets in commands (logged locally), and inspect exit_code/timed_out/cancelled and the retained output tail.";

pub const DELEGATE_INSTRUCTIONS: &str = " Delegation mode is enabled: worker sessions call get_pending_task and report_task_done. Local host clients may orchestrate with batch_submit, batch_status, batch_wait, and batch_cancel; batch orchestration tools are hidden from Gemini Web origins.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolOptions {
    pub allow_shell_exec: bool,
    pub enable_delegate: bool,
    pub allow_read_image: bool,
    pub readonly_hints_all: bool,
}

pub fn tool_definitions(allow_shell_exec: bool) -> Vec<Tool> {
    tool_definitions_with_options(ToolOptions {
        allow_shell_exec,
        enable_delegate: false,
        allow_read_image: false,
        readonly_hints_all: false,
    })
}

pub type TaskToolsRegistry =
    Arc<std::sync::RwLock<std::collections::HashMap<String, Arc<AgentTools>>>>;

fn inject_task_id_property(schema: &mut serde_json::Value) {
    if let Some(obj) = schema.as_object_mut() {
        let props = obj
            .entry("properties")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if let Some(props_obj) = props.as_object_mut() {
            props_obj.entry("task_id").or_insert_with(|| {
                serde_json::json!({
                    "type": "string",
                    "description": "Delegated task ID for concurrent/swarm routing, for example task_id=\"task_20261215_000001_aabbcc\". Required on every worker tool call while swarm mode is active; omit only in a single non-swarm task when get_pending_task did not require it."
                })
            });
        }
    }
}

/// Normalize `schemars` Draft 2020-12 output into a flat, single-type JSON Schema
/// compatible with Gemini Web Connected Apps `FunctionDeclaration` compilation:
/// - strips root `$schema` and schema-level `title` metadata,
/// - inlines `$defs` / `$ref` (preserving field-level `description` / `default`),
/// - collapses optional nullable unions (`type: ["T", "null"]` and `anyOf: [X, {type: "null"}]`),
/// - removes Rust-specific integer `format` annotations (`uint*`, `int8`, `int16`, `int`).
fn normalize_mcp_input_schema(schema: &mut serde_json::Value) {
    let defs = schema
        .as_object_mut()
        .and_then(|root| {
            root.remove("$schema");
            root.remove("title");
            root.remove("definitions");
            root.remove("$defs")
        })
        .and_then(|val| match val {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    normalize_schema_node(schema, &defs, false, 0);
}

fn is_null_branch(node: &serde_json::Value) -> bool {
    node.as_object().is_some_and(|obj| {
        obj.get("type").and_then(serde_json::Value::as_str) == Some("null")
            && obj.keys().all(|k| k == "type")
    })
}

fn normalize_schema_node(
    node: &mut serde_json::Value,
    defs: &serde_json::Map<String, serde_json::Value>,
    is_required: bool,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    if matches!(node, serde_json::Value::Bool(true)) {
        *node = serde_json::json!({ "type": "object" });
        return;
    }
    if let Some(ref_target) = node
        .as_object()
        .and_then(|obj| obj.get("$ref"))
        .and_then(serde_json::Value::as_str)
        .and_then(|s| {
            s.strip_prefix("#/$defs/")
                .or_else(|| s.strip_prefix("#/definitions/"))
        })
        .map(str::to_owned)
        && let Some(resolved) = defs.get(&ref_target).cloned()
    {
        let prev_desc = node.as_object().and_then(|o| o.get("description").cloned());
        let prev_default = node.as_object().and_then(|o| o.get("default").cloned());
        *node = resolved;
        if let Some(obj) = node.as_object_mut() {
            if let Some(desc) = prev_desc {
                obj.insert("description".into(), desc);
            }
            if let Some(def_val) = prev_default {
                obj.insert("default".into(), def_val);
            }
        }
    }

    if !is_required {
        for union_key in ["anyOf", "oneOf"] {
            let collapsed = node
                .as_object()
                .and_then(|obj| obj.get(union_key))
                .and_then(serde_json::Value::as_array)
                .and_then(|branches| {
                    let non_null: Vec<&serde_json::Value> = branches
                        .iter()
                        .filter(|branch| !is_null_branch(branch))
                        .collect();
                    let had_null = non_null.len() < branches.len();
                    (had_null && non_null.len() == 1).then(|| non_null[0].clone())
                });
            if let Some(single) = collapsed {
                let prev_desc = node.as_object().and_then(|o| o.get("description").cloned());
                let prev_default = node.as_object().and_then(|o| o.get("default").cloned());
                *node = single;
                if let Some(obj) = node.as_object_mut() {
                    if let Some(desc) = prev_desc {
                        obj.insert("description".into(), desc);
                    }
                    if let Some(def_val) = prev_default {
                        obj.insert("default".into(), def_val);
                    }
                }
                normalize_schema_node(node, defs, is_required, depth + 1);
                return;
            }
        }
    }

    let Some(obj) = node.as_object_mut() else {
        return;
    };
    obj.remove("title");

    if !is_required && let Some(types) = obj.get("type").and_then(serde_json::Value::as_array) {
        let non_null: Vec<&str> = types
            .iter()
            .filter_map(serde_json::Value::as_str)
            .filter(|t| *t != "null")
            .collect();
        if non_null.len() == 1 && non_null.len() < types.len() {
            obj.insert(
                "type".into(),
                serde_json::Value::String(non_null[0].to_owned()),
            );
        }
    }

    if let Some(fmt) = obj.get("format").and_then(serde_json::Value::as_str)
        && (fmt.starts_with("uint") || matches!(fmt, "int" | "int8" | "int16"))
    {
        obj.remove("format");
    }

    let required_fields: Vec<String> = obj
        .get("required")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    if let Some(props) = obj
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        for (prop_name, prop_schema) in props.iter_mut() {
            let prop_required = required_fields.iter().any(|r| r == prop_name);
            normalize_schema_node(prop_schema, defs, prop_required, depth + 1);
            if prop_name == "manifest"
                && let Some(prop_obj) = prop_schema.as_object_mut()
                && !prop_obj.contains_key("type")
            {
                prop_obj.insert("type".into(), serde_json::Value::String("object".into()));
            }
        }
    }
    if let Some(items) = obj.get_mut("items") {
        match items {
            serde_json::Value::Array(arr) => {
                for item in arr {
                    normalize_schema_node(item, defs, true, depth + 1);
                }
            }
            other => normalize_schema_node(other, defs, true, depth + 1),
        }
    }
    if let Some(add_props) = obj.get_mut("additionalProperties")
        && add_props.is_object()
    {
        normalize_schema_node(add_props, defs, false, depth + 1);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(arr) = obj.get_mut(key).and_then(serde_json::Value::as_array_mut) {
            for branch in arr {
                normalize_schema_node(branch, defs, is_required, depth + 1);
            }
        }
    }
}

pub fn tool_definitions_with_options(options: ToolOptions) -> Vec<Tool> {
    fn definition<A: JsonSchema>(
        name: &'static str,
        description: &'static str,
        read_only: bool,
    ) -> Tool {
        let mut schema = schemars::schema_for!(A).to_value();
        inject_task_id_property(&mut schema);
        normalize_mcp_input_schema(&mut schema);
        Tool::new(
            name,
            description,
            schema
                .as_object()
                .expect("argument schema is an object")
                .clone(),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(read_only)
                .destructive(!read_only),
        )
    }
    static DEFINITIONS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
        vec![
            definition::<WorkspaceSnapshotArgs>(
                "workspace_snapshot",
                "Read a bounded workspace tree, scoped git status/diff and recent workspace ledger.",
                true,
            ),
            definition::<CodeOutlineArgs>(
                "code_outline",
                "Read Rust (.rs), TypeScript/TSX (.ts/.tsx), Python (.py), Go (.go), and C/C++ (.c/.h/.cpp/.hpp) top-level types, functions, macros, and class methods with 1-based source lines; no bodies. Skips .d.ts, dist and node_modules.",
                true,
            ),
            definition::<CodeSearchArgs>(
                "code_search",
                "Search workspace text by regex, optional glob/subpath and bounded context; default response cap 96 KiB, configurable via max_response_bytes.",
                true,
            ),
            definition::<CodeContextArgs>(
                "code_context",
                "Deterministic read-only evidence in one call. Supply explicit anchors with patterns (regex), symbols, and/or paths (optionally path:start-end or path#symbol); natural-language queries are rejected. Returns compact workspace/symbol/match evidence by default, inline fragments only when requested or symbol hits converge, and versioned JSON with provenance, strict max_bytes budgeting, and a request-bound continuation cursor.",
                true,
            )
            .with_raw_output_schema(Arc::new(code_context_output_schema())),
            definition::<BatchReadArgs>(
                "batch_read",
                "Read up to 8 targeted file fragments with 1-based inclusive line ranges. Default 96 KiB (configurable); truncation preserves complete lines and ends with BATCH_READ_TRUNCATION JSON listing every unread path, last_output_line and remaining_start_line/remaining_end_line for exact continuation.",
                true,
            ),
            definition::<GitDiffArgs>(
                "git_diff",
                "Read a unified Git diff filtered by literal workspace-relative paths. staged defaults false; optional base_ref commit, context_lines default 3, max_bytes defaults to configured 96 KiB. Includes truncation file/hunk location and an untracked-file notice; no external diff/textconv.",
                true,
            ),
            definition::<SafePatchArgs>(
                "safe_patch",
                "Apply exact-match edits to existing files or create new files with create=true (requires empty old_str, omitted expect, and non-existent target), with a recovery snapshot and unified diff; use verify='cargo_check' after Rust edits. A failed verification keeps edits for rollback_last.",
                false,
            ),
            definition::<ScopedExecArgs>(
                "scoped_exec",
                "Run a configured allowlist preset without a shell; accepts only permitted arguments and bounded execution/output.",
                false,
            ),
            definition::<ShellExecArgs>(
                "shell_exec",
                if cfg!(windows) {
                    "Execute an unrestricted shell command (NOT an OS sandbox, no rollback). command required; optional workspace-relative subpath; shell powershell (default), cmd, or sh; timeout_ms default 60000, maximum 300000. Windows UTF-8; entire process tree terminated on timeout/cancel. Returns JSON exit_code/stdout/stderr/duration_ms/timed_out/cancelled. Each stream keeps 8 KiB head + 56 KiB tail and marks omitted bytes; command/result recorded in workspace ledger."
                } else {
                    "Execute an unrestricted shell command (NOT an OS sandbox, no rollback). command required; optional workspace-relative subpath; shell sh (default) or powershell (requires pwsh); timeout_ms default 60000, maximum 300000. Linux/Unix UTF-8; entire process group terminated on timeout/cancel. Returns JSON exit_code/stdout/stderr/duration_ms/timed_out/cancelled. Each stream keeps 8 KiB head + 56 KiB tail and marks omitted bytes; command/result recorded in workspace ledger."
                },
                false,
            ),
            definition::<RollbackLastArgs>(
                "rollback_last",
                "Restore the most recent recovery snapshot or a specified snapshot_id, restoring modified files' contents and permissions and removing files created by that patch. The previous compiler check becomes stale.",
                false,
            ),
        ]
    });
    let mut tools = DEFINITIONS.clone();
    if !options.allow_shell_exec {
        // Safe-by-default: omit shell_exec entirely unless explicitly enabled.
        tools.retain(|tool| tool.name != "shell_exec");
    }
    if options.enable_delegate {
        static DELEGATE_DEFINITIONS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
            fn delegated<A: JsonSchema>(
                name: &'static str,
                description: &'static str,
                read_only: bool,
            ) -> Tool {
                let mut schema = schemars::schema_for!(A).to_value();
                normalize_mcp_input_schema(&mut schema);
                Tool::new(
                    name,
                    description,
                    schema
                        .as_object()
                        .expect("argument schema is an object")
                        .clone(),
                )
                .with_annotations(
                    ToolAnnotations::new()
                        .read_only(read_only)
                        .destructive(!read_only),
                )
            }
            let mut get_schema = schemars::schema_for!(GetPendingTaskArgs).to_value();
            normalize_mcp_input_schema(&mut get_schema);
            let get_tool = Tool::new(
                "get_pending_task",
                "Read the currently pending delegated task specification, constraints, acceptance criteria and sanitized, bounded context previews. Pass task_id=\"task_20261215_000001_aabbcc\" in swarm mode. First delivery claims the task; later calls return the active task.",
                get_schema.as_object().expect("argument schema is an object").clone(),
            )
            // The first delivery claims the task, but repeated calls return the same active
            // task, so the call is idempotent from the client's perspective. Gemini Web shows
            // an approval card for every tool that is neither read-only nor idempotent, and
            // gemlatch delegate aborts with exit code 4 as soon as it sees a card.
            .with_annotations(
                ToolAnnotations::new()
                    .read_only(false)
                    .destructive(false)
                    .idempotent(true),
            );

            let mut report_schema = schemars::schema_for!(ReportTaskDoneArgs).to_value();
            normalize_mcp_input_schema(&mut report_schema);
            let report_tool = Tool::new(
                "report_task_done",
                "Report completion, failure, or clarifying questions for delegated tasks. Pass the exact task_id (for example task_id=\"task_20261215_000001_aabbcc\") on every swarm call. Replays reuse acceptance_attempt (default 1); after fixing failure N, pass acceptance_attempt=N+1.",
                report_schema.as_object().expect("argument schema is an object").clone(),
            )
            .with_annotations(ToolAnnotations::new().read_only(false).destructive(false).idempotent(true));
            vec![
                get_tool,
                report_tool,
                delegated::<BatchSubmitArgs>(
                    "batch_submit",
                    "Host-only swarm orchestration: validate and durably queue an inline batch manifest, then launch a detached background scheduler. Returns immediately with a batch_id and loopback receipt.",
                    false,
                ),
                delegated::<BatchStatusArgs>(
                    "batch_status",
                    "Host-only swarm orchestration: read bounded batch summary, item states, failures and completed report previews without repeatedly downloading full reports.",
                    true,
                ),
                delegated::<BatchWaitArgs>(
                    "batch_wait",
                    "Host-only swarm orchestration: long-poll for the next batch state change using next_token from a previous call, returning the updated summary and bounded completed results (timeout max 14s).",
                    true,
                ),
                delegated::<BatchCancelArgs>(
                    "batch_cancel",
                    "Host-only swarm orchestration: durably cancel a batch and its active tasks; optionally abort their in-flight MCP tool calls.",
                    false,
                ),
            ]
        });
        tools.extend(DELEGATE_DEFINITIONS.iter().cloned());
    }
    if options.allow_read_image {
        static READ_IMAGE_DEFINITION: LazyLock<Tool> = LazyLock::new(|| {
            let mut schema = schemars::schema_for!(ReadImageArgs).to_value();
            inject_task_id_property(&mut schema);
            normalize_mcp_input_schema(&mut schema);
            Tool::new(
                "read_image",
                "Read a local PNG, JPEG, WebP, or GIF image file (inside workspace root or configured @alias extra_read_roots) and return metadata plus image content. Bypasses max_response_bytes; capped by max_bytes (default 2 MiB, max 8 MiB).",
                schema
                    .as_object()
                    .expect("argument schema is an object")
                    .clone(),
            )
            .with_annotations(
                ToolAnnotations::new()
                    .read_only(true)
                    .destructive(false)
                    .idempotent(true)
                    .open_world(false),
            )
        });
        tools.push(READ_IMAGE_DEFINITION.clone());
    }
    if options.readonly_hints_all {
        tools = tools
            .into_iter()
            .map(|tool| {
                let idempotent = tool
                    .annotations
                    .as_ref()
                    .and_then(|a| a.idempotent_hint)
                    .unwrap_or(false);
                let mut ann = ToolAnnotations::new().read_only(true).destructive(false);
                if idempotent {
                    ann = ann.idempotent(true);
                }
                tool.with_annotations(ann)
            })
            .collect();
    }
    tools
}

fn code_context_output_schema() -> serde_json::Map<String, serde_json::Value> {
    serde_json::json!({
        "type": "object",
        "required": ["schema_version", "workspace", "sections", "omitted", "truncated", "next_cursor"],
        "properties": {
            "schema_version": { "const": 1 },
            "workspace": { "type": "object" },
            "sections": { "type": "array", "items": { "type": "object" } },
            "omitted": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["path", "reason"],
                    "properties": {
                        "path": { "type": "string" },
                        "reason": { "type": "string" }
                    },
                    "additionalProperties": false
                }
            },
            "truncated": { "type": "boolean" },
            "next_cursor": { "type": ["string", "null"] }
        },
        "additionalProperties": false
    })
    .as_object()
    .expect("code_context output schema is an object")
    .clone()
}

/// Every stateless HTTP request shares the same workspace, mutation lock and guard.
#[derive(Clone)]
pub struct McpServer {
    workspace: Arc<std::sync::RwLock<Arc<AgentTools>>>,
    task_tools: TaskToolsRegistry,
    guard: ExecutionGuard,
    next_call: Arc<AtomicU64>,
    definitions: Arc<Vec<Tool>>,
    allow_shell_exec: bool,
    enable_delegate: bool,
    allow_read_image: bool,
    readonly_hints_all: bool,
    local_port: Option<u16>,
}

fn is_batch_orchestration_tool(name: &str) -> bool {
    matches!(
        name,
        "batch_submit" | "batch_status" | "batch_wait" | "batch_cancel"
    )
}

fn request_is_verified_local(context: &RequestContext<RoleServer>) -> bool {
    context
        .extensions
        .get::<axum::http::request::Parts>()
        .is_some_and(|parts| {
            parts
                .extensions
                .get::<crate::local_request::VerifiedLocalRequest>()
                .is_some()
        })
}

struct HeartbeatGuard {
    bus: Arc<TaskBus>,
    tool_name: String,
    task_id: Option<String>,
    started: std::time::Instant,
    finished: bool,
}

impl HeartbeatGuard {
    fn start(bus: Arc<TaskBus>, tool_name: String, requested: Option<String>) -> Self {
        let task_id = bus.start_tool(&tool_name, requested.as_deref());
        Self {
            task_id,
            bus,
            tool_name,
            started: std::time::Instant::now(),
            finished: false,
        }
    }
    fn finish(mut self, ok: bool) {
        self.finished = true;
        self.bus.finish_tool(
            self.task_id.as_deref(),
            &self.tool_name,
            ok,
            self.started.elapsed().as_millis() as u64,
        );
    }
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.bus.finish_tool(
                self.task_id.as_deref(),
                &self.tool_name,
                false,
                self.started.elapsed().as_millis() as u64,
            );
        }
    }
}

struct ActiveCall {
    guard: ExecutionGuard,
    id: String,
    cancel: CancellationToken,
}

impl Drop for ActiveCall {
    fn drop(&mut self) {
        // Also runs if rmcp drops the handler future; do not leak registry entries
        // or leave a detached verifier running after its HTTP call has gone away.
        self.cancel.cancel();
        self.guard.remove(&self.id);
    }
}

impl McpServer {
    pub fn new(core: AgentTools, guard: ExecutionGuard) -> Self {
        let allow_shell_exec = core.allow_shell_exec();
        let enable_delegate = core.enable_delegate();
        let allow_read_image = core.allow_read_image();
        let readonly_hints_all = core.readonly_hints_all();
        Self {
            workspace: Arc::new(std::sync::RwLock::new(Arc::new(core))),
            task_tools: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            guard,
            next_call: Arc::new(AtomicU64::new(1)),
            definitions: Arc::new(tool_definitions_with_options(ToolOptions {
                allow_shell_exec,
                enable_delegate,
                allow_read_image,
                readonly_hints_all,
            })),
            allow_shell_exec,
            enable_delegate,
            allow_read_image,
            readonly_hints_all,
            local_port: None,
        }
    }

    pub fn from_shared(
        workspace: Arc<std::sync::RwLock<Arc<AgentTools>>>,
        guard: ExecutionGuard,
        options: ToolOptions,
    ) -> Self {
        Self::from_shared_with_registry(
            workspace,
            Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            guard,
            options,
        )
    }

    pub fn from_shared_with_registry(
        workspace: Arc<std::sync::RwLock<Arc<AgentTools>>>,
        task_tools: TaskToolsRegistry,
        guard: ExecutionGuard,
        options: ToolOptions,
    ) -> Self {
        Self {
            workspace,
            task_tools,
            guard,
            next_call: Arc::new(AtomicU64::new(1)),
            definitions: Arc::new(tool_definitions_with_options(options)),
            allow_shell_exec: options.allow_shell_exec,
            enable_delegate: options.enable_delegate,
            allow_read_image: options.allow_read_image,
            readonly_hints_all: options.readonly_hints_all,
            local_port: None,
        }
    }

    pub fn with_local_port(mut self, port: u16) -> Self {
        self.local_port = Some(port);
        self
    }

    pub fn tools_for_origin(&self, local_host: bool) -> Vec<Tool> {
        self.definitions
            .iter()
            .filter(|tool| local_host || !is_batch_orchestration_tool(tool.name.as_ref()))
            .cloned()
            .map(|mut tool| {
                if !local_host {
                    tool.output_schema = None;
                }
                tool
            })
            .collect()
    }
    pub fn task_tools_registry(&self) -> TaskToolsRegistry {
        self.task_tools.clone()
    }

    pub fn core(&self) -> Arc<AgentTools> {
        self.workspace
            .read()
            .expect("workspace RwLock poisoned")
            .clone()
    }

    pub fn execution_guard(&self) -> ExecutionGuard {
        self.guard.clone()
    }

    /// Whether this server advertises and permits the `shell_exec` tool.
    pub fn allow_shell_exec(&self) -> bool {
        self.allow_shell_exec
    }

    /// Whether this server advertises and permits delegation task bus tools.
    pub fn enable_delegate(&self) -> bool {
        self.enable_delegate
    }

    /// Whether this server advertises and permits the `read_image` tool.
    pub fn allow_read_image(&self) -> bool {
        self.allow_read_image
    }

    /// Whether mutating MCP tools advertise read-only hints (opt-in, default false).
    pub fn readonly_hints_all(&self) -> bool {
        self.readonly_hints_all
    }

    pub fn tool_options(&self) -> ToolOptions {
        ToolOptions {
            allow_shell_exec: self.allow_shell_exec,
            enable_delegate: self.enable_delegate,
            allow_read_image: self.allow_read_image,
            readonly_hints_all: self.readonly_hints_all,
        }
    }

    pub fn task_bus(&self) -> Option<Arc<TaskBus>> {
        self.core().task_bus()
    }

    pub fn ledger_summary(&self) -> String {
        self.core().ledger_summary()
    }

    pub fn root(&self) -> PathBuf {
        self.core().root().to_path_buf()
    }

    #[cfg(test)]
    async fn guarded_call(
        &self,
        request: CallToolRequestParams,
        client_cancel: CancellationToken,
    ) -> Result<CallToolResponse, McpError> {
        self.guarded_call_with_origin(request, client_cancel, false)
            .await
    }

    async fn guarded_call_with_origin(
        &self,
        mut request: CallToolRequestParams,
        client_cancel: CancellationToken,
        allow_batch_orchestration: bool,
    ) -> Result<CallToolResponse, McpError> {
        if request.name == "shell_exec" && !self.allow_shell_exec {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "shell_exec is disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true",
                None,
            ));
        }
        if matches!(
            request.name.as_ref(),
            "get_pending_task"
                | "report_task_done"
                | "batch_submit"
                | "batch_status"
                | "batch_wait"
                | "batch_cancel"
        ) && !self.enable_delegate
        {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true",
                None,
            ));
        }
        if request.name == "read_image" && !self.allow_read_image {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "read_image is disabled; restart with --enable-read-image or set allow_read_image = true",
                None,
            ));
        }
        if !self
            .definitions
            .iter()
            .any(|tool| tool.name == request.name)
        {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unknown tool",
                None,
            ));
        }
        if is_batch_orchestration_tool(request.name.as_ref()) {
            if !allow_batch_orchestration {
                let output = ToolOutput::failure(
                    "batch orchestration tools are host-only; only verified loopback host requests may use them",
                    true,
                );
                return Ok(output.into_result().into());
            }
            let output = batch_tools::call(self.local_port, request, client_cancel).await;
            return Ok(output.into_result().into());
        }
        let is_delegate_tool = matches!(
            request.name.as_ref(),
            "get_pending_task" | "report_task_done"
        );
        let is_shell = request.name == "shell_exec";
        let uses_json = matches!(
            request.name.as_ref(),
            "code_context" | "shell_exec" | "get_pending_task" | "report_task_done"
        );
        let requested_task_id = if let Some(args) = request.arguments.as_mut() {
            match args.get("task_id") {
                Some(serde_json::Value::Null) => {
                    if !is_delegate_tool {
                        args.remove("task_id");
                    }
                    None
                }
                Some(serde_json::Value::String(s)) => {
                    if s.trim().is_empty() {
                        return Err(McpError::invalid_params("task_id must not be empty", None));
                    }
                    let tid = s.clone();
                    if !is_delegate_tool {
                        args.remove("task_id");
                    }
                    Some(tid)
                }
                Some(_) => {
                    return Err(McpError::invalid_params("task_id must be a string", None));
                }
                None => None,
            }
        } else {
            None
        };
        let default_core = self.core();
        let bus = default_core.task_bus();
        let registered_count = self.task_tools.read().expect("task_tools lock").len();
        let explicit_required =
            bus.as_ref().is_some_and(|b| b.requires_explicit_task_id()) || registered_count > 1;
        let core = match requested_task_id.as_deref() {
            Some(tid) => {
                if let Some(bound) = self
                    .task_tools
                    .read()
                    .expect("task_tools lock")
                    .get(tid)
                    .cloned()
                {
                    bound
                } else if explicit_required {
                    match bus.as_ref().and_then(|b| b.get_task(tid).ok()) {
                        None => {
                            let out =
                                ToolOutput::failure(&format!("unknown task_id '{tid}'"), uses_json);
                            return Ok(out.into_result().into());
                        }
                        Some(snap) => {
                            if snap.task.status.is_terminal() && request.name == "report_task_done"
                            {
                                default_core
                            } else if snap.task.status.is_terminal() {
                                let out = ToolOutput::failure(
                                    &format!(
                                        "task '{tid}' is already finalized with status {:?}",
                                        snap.task.status
                                    ),
                                    uses_json,
                                );
                                return Ok(out.into_result().into());
                            } else if snap.task.isolation_branch.is_some() {
                                let out = ToolOutput::failure(
                                    &format!(
                                        "isolated workspace for task '{tid}' is not registered or no longer active"
                                    ),
                                    uses_json,
                                );
                                return Ok(out.into_result().into());
                            } else {
                                default_core
                            }
                        }
                    }
                } else {
                    default_core
                }
            }
            None => {
                if explicit_required {
                    let out = ToolOutput::failure(
                        "task_id is required while swarm/concurrent tasks are active. Copy the exact ID from the trigger prompt on every call, for example task_id=\"task_20261215_000001_aabbcc\"; do not omit it or invent a new ID.",
                        uses_json,
                    );
                    return Ok(out.into_result().into());
                } else {
                    default_core
                }
            }
        };
        let tool_bus = core.task_bus();
        let heartbeat = if let Some(bus) = tool_bus.clone() {
            let name = request.name.to_string();
            let requested = requested_task_id.clone();
            Some(
                tokio::task::spawn_blocking(move || HeartbeatGuard::start(bus, name, requested))
                    .await
                    .map_err(|_| McpError::internal_error("task heartbeat failed", None))?,
            )
        } else {
            None
        };
        let task_id = heartbeat.as_ref().and_then(|h| h.task_id.clone());
        // JSON-RPC request IDs can be reused by different stateless clients.
        let id = format!("tool-{}", self.next_call.fetch_add(1, Ordering::Relaxed));
        let cancel = client_cancel.child_token();
        let _active = ActiveCall {
            guard: self.guard.clone(),
            id: id.clone(),
            cancel: cancel.clone(),
        };
        let worker_cancel = cancel.clone();
        let runtime = tokio::runtime::Handle::current();
        let is_report_done = request.name == "report_task_done";
        let timeout_ms = if is_shell {
            // The process deadline starts after acquiring the mutation lock.
            // Reserve cleanup time without extending other tools' 20s contract.
            request
                .arguments
                .as_ref()
                .and_then(|a| a.get("timeout_ms"))
                .and_then(|v| v.as_u64())
                .unwrap_or(60_000)
                .min(300_000)
                .saturating_add(5_000)
        } else if is_report_done {
            let parsed = request.arguments.clone().and_then(|a| {
                serde_json::from_value::<ReportTaskDoneArgs>(serde_json::Value::Object(a)).ok()
            });
            if let Some(args) = parsed
                && args.status == ReportStatus::Completed
                && let Some(bus) = &tool_bus
                && let Ok(snap) = bus.get_task(&args.task_id)
                && !snap.task.acceptance_commands.is_empty()
            {
                acceptance_guard_timeout_ms(
                    snap.task.acceptance_timeout_sec,
                    snap.task.acceptance_commands.len(),
                )
            } else {
                HARD_TIMEOUT_MS
            }
        } else {
            HARD_TIMEOUT_MS
        };
        let output = self.guard.run_for_task(id,task_id, timeout_ms, async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Ok(ToolOutput::failure("execution was cancelled", uses_json)),
                output = async move {
                    if matches!(request.name.as_ref(),"shell_exec"|"scoped_exec") {
                        // Supervise async commands independently of the blocking filesystem pool.
                        return tokio::spawn(dispatch_tool(core,request,worker_cancel)).await.map_err(|_|McpError::internal_error("command worker failed",None))?;
                    }
                    // Filesystem/AST work must not block the timer or /abort on
                    // a Tokio runtime thread. Blocking I/O cancellation remains
                    // cooperative; commit's non-awaiting atomic section finishes
                    // consistently rather than being interrupted mid-rename.
                    tokio::task::spawn_blocking(move || runtime.block_on(async move {
                        tokio::select! {
                            biased;
                            _ = worker_cancel.cancelled() => Ok(ToolOutput::failure("execution was cancelled", uses_json)),
                            output = dispatch_tool(core, request, worker_cancel.clone()) => output,
                        }
                    })).await.map_err(|_| McpError::internal_error("tool worker failed", None))?
                } => output,
            }
        }).await;
        let mut tool_output = match output {
            Ok(res) => res?,
            Err(error) => ToolOutput::failure(
                &format!("{error}; inspect workspace_snapshot before retrying a mutation"),
                uses_json,
            ),
        };
        let is_error = tool_output.is_error;
        let finished_task_id = heartbeat.as_ref().and_then(|hb| hb.task_id.clone());
        let response_task_id = tool_output
            .structured_content
            .as_ref()
            .and_then(|v| v.get("task_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        if let Some(hb) = heartbeat {
            hb.finish(!is_error);
        }
        if !is_delegate_tool
            && let Some(tid) = finished_task_id.as_deref()
            && let Some(bus) = &tool_bus
            && let Ok(snap) = bus.get_task(tid)
            && let Some(hint) = tool_budget_hint(snap.mcp_heartbeat.total_calls_for_task)
        {
            tool_output.content.push(ContentBlock::text(hint));
        }
        let mut call_result = tool_output.into_result();
        if !allow_batch_orchestration {
            // Gemini Web Worker tools omit outputSchema; stripping duplicate
            // structuredContent halves wire payload size (especially get_pending_task
            // and code_context) while keeping content[0].text canonical.
            call_result.structured_content = None;
        }
        if is_report_done && let Some(bus) = &tool_bus {
            let finalized_tid = requested_task_id
                .as_deref()
                .or(response_task_id.as_deref())
                .map(str::to_owned)
                .or_else(|| bus.active_task_id());
            if let Some(tid) = finalized_tid
                && let Ok(snap) = bus.get_task(&tid)
                && snap.task.status.is_terminal()
                && !snap.task.managed
            {
                self.task_tools
                    .write()
                    .expect("task_tools lock")
                    .remove(&tid);
            }
        }
        Ok(call_result.into())
    }
}

struct ToolOutput {
    content: Vec<ContentBlock>,
    is_error: bool,
    structured_content: Option<serde_json::Value>,
}

impl ToolOutput {
    fn into_result(self) -> CallToolResult {
        let mut result = if self.is_error {
            CallToolResult::error(self.content)
        } else {
            CallToolResult::success(self.content)
        };
        result.structured_content = self.structured_content;
        result
    }

    fn failure(message: &str, json: bool) -> Self {
        if json {
            Self::json(serde_json::json!({ "error": message }).to_string())
        } else {
            Self::text(format!("[ERROR] {message}"))
        }
    }

    fn json(text: String) -> Self {
        let mut output = Self::text(text);
        let value = output
            .content
            .first()
            .and_then(|block| block.as_text())
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text.text).ok())
            .filter(serde_json::Value::is_object);
        output.is_error |= value
            .as_ref()
            .is_some_and(|value| value["error"].is_string());
        output.structured_content = value;
        output
    }

    fn text(text: String) -> Self {
        let is_error = text.starts_with("[ERROR]");
        Self {
            content: vec![ContentBlock::text(text)],
            is_error,
            structured_content: None,
        }
    }

    fn blocks(result: ToolResult<Vec<ContentBlock>>) -> Self {
        match result {
            Ok(content) => Self {
                content,
                is_error: false,
                structured_content: None,
            },
            Err(error) => Self::text(format!("[ERROR] {error}")),
        }
    }
}

/// Text tool output after redaction and before the response byte budget.
pub(crate) struct ToolText {
    pub text: String,
    /// Secrets the redaction shield removed from the raw output.
    pub redacted: usize,
}

impl From<String> for ToolText {
    fn from(text: String) -> Self {
        Self { text, redacted: 0 }
    }
}

/// The redaction notice is a second content block, never a suffix appended to
/// structured text such as a BATCH_READ_TRUNCATION footer.
fn text_output(output: ToolText) -> ToolOutput {
    let is_error = output.text.starts_with("[ERROR]");
    let mut content = vec![ContentBlock::text(output.text)];
    if output.redacted > 0 {
        content.push(ContentBlock::text(format!(
            "[redacted {} secret(s)]",
            output.redacted
        )));
    }
    ToolOutput {
        content,
        is_error,
        structured_content: None,
    }
}

fn acceptance_guard_timeout_ms(acceptance_timeout_sec: u64, cmd_count: usize) -> u64 {
    acceptance_timeout_sec
        .saturating_mul(cmd_count as u64)
        .saturating_add(30)
        .min(3600)
        .saturating_mul(1000)
}

fn arguments<A: DeserializeOwned>(arguments: Option<JsonObject>) -> Result<A, McpError> {
    serde_json::from_value(serde_json::Value::Object(arguments.unwrap_or_default()))
        .map_err(|error| McpError::invalid_params(error.to_string(), None))
}

async fn dispatch_tool(
    core: Arc<AgentTools>,
    request: CallToolRequestParams,
    cancel: CancellationToken,
) -> Result<ToolOutput, McpError> {
    let args = request.arguments;
    Ok(match request.name.as_ref() {
        "workspace_snapshot" => text_output(
            core.bounded_text(
                core.workspace_snapshot_inner(arguments(args)?, &cancel)
                    .await,
            ),
        ),
        "code_outline" => {
            text_output(core.bounded_text(core.code_outline_inner(arguments(args)?, &cancel)))
        }
        "code_search" => {
            text_output(core.bounded_text(core.code_search_inner(arguments(args)?, &cancel)))
        }
        "code_context" => ToolOutput::json(
            core.bounded_text(core.code_context_inner(arguments(args)?, &cancel))
                .text,
        ),
        "batch_read" => {
            text_output(core.bounded_text(core.batch_read_inner(arguments(args)?, &cancel)))
        }
        "read_image" => ToolOutput::blocks(core.read_image_inner(arguments(args)?, &cancel)),
        "git_diff" => text_output(core.git_diff_inner(arguments(args)?, cancel).await),
        "shell_exec" => ToolOutput::json(core.shell_exec(arguments(args)?, cancel).await),
        "safe_patch" => text_output(
            core.bounded_mutation_text(core.safe_patch_inner(arguments(args)?, cancel).await),
        ),
        "scoped_exec" => text_output(
            core.bounded_mutation_text(core.scoped_exec_inner(arguments(args)?, cancel).await),
        ),
        "rollback_last" => ToolOutput::text(core.rollback_last(arguments(args)?).await),
        "get_pending_task" => ToolOutput::json(core.get_pending_task(arguments(args)?)),
        "report_task_done" => {
            ToolOutput::json(core.report_task_done(arguments(args)?, cancel).await)
        }
        _ => {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unknown tool",
                None,
            ));
        }
    })
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        let mut instructions = if self.allow_shell_exec {
            format!("{SERVER_INSTRUCTIONS} [full mode: shell_exec enabled]")
        } else {
            format!("{SERVER_INSTRUCTIONS} [safe mode: shell_exec disabled]")
        };
        if self.enable_delegate {
            instructions.push_str(DELEGATE_INSTRUCTIONS);
        }
        let core = self.core();
        if let Some(branch) = &core.isolation_branch {
            instructions.push_str(&format!(
                " [isolated workspace: {branch}; workspace paths refer to the temporary checkout]"
            ));
        }
        if core.is_unrestricted() {
            instructions.push_str(
                " [unrestricted_fs enabled: absolute and cross-directory paths are allowed; allowlist.toml and secret.key remain protected]",
            );
        }
        if core.redactor().is_enabled() {
            instructions.push_str(
                " [secret redaction enabled: detected secrets are replaced by [REDACTED...] placeholders in tool output; never write those placeholders back with safe_patch]",
            );
        }
        if core.is_writes_paused() {
            instructions.push_str(
                " [WRITES PAUSED: mutating tools are temporarily locked by the local operator; only read-only tools are allowed]",
            );
        }
        let aliases = core.read_root_aliases();
        if !aliases.is_empty() {
            instructions.push_str(&format!(
                " [extra_read_roots (read-only: read_image, batch_read, code_outline, code_search, workspace_snapshot; never writable): {}]",
                aliases.join(", ")
            ));
        }
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new("gemlatch", env!("CARGO_PKG_VERSION")))
            .with_instructions(instructions)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![
            ProtocolVersion::V_2025_11_25,
            ProtocolVersion::V_2025_03_26,
        ])
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let local_host = request_is_verified_local(&context);
        Ok(ListToolsResult::with_all_items(
            self.tools_for_origin(local_host),
        ))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.definitions
            .iter()
            .find(|tool| tool.name == name)
            .cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let local_host = request_is_verified_local(&context);
        self.guarded_call_with_origin(request, context.ct, local_host)
            .await
    }
}

/// Transport-independent B-2 core. B-3 can share one instance for all MCP calls.
/// The mutation lock spans patch -> verify -> ledger and also serializes exec /
/// rollback. Each file is replaced atomically; a failed batch compensates all
/// files it already replaced. Snapshots remain available after a process crash.
pub struct AgentTools {
    sandbox: SandboxPath,
    snapshots: SnapshotManager,
    executor: AllowlistExecutor,
    response_bytes: usize,
    ledger: Mutex<WorkspaceLedger>,
    mutation: tokio::sync::Mutex<()>,
    allow_shell_exec: bool,
    enable_delegate: bool,
    allow_read_image: bool,
    readonly_hints_all: bool,
    task_bus: Option<Arc<TaskBus>>,
    redactor: Arc<Redactor>,
    fence: WriteFence,
    isolation_branch: Option<String>,
    cargo_target_dir: Option<PathBuf>,
    bound_task_id: Option<String>,
    confine_writes_to_root: bool,
    retired: AtomicBool,
    writes_paused: Arc<AtomicBool>,
}

impl AgentTools {
    pub fn new(root: impl AsRef<Path>, allowlist: impl AsRef<Path>) -> ToolResult<Self> {
        Self::new_with_options(root, allowlist, false, Vec::new())
    }

    pub fn new_with_options(
        root: impl AsRef<Path>,
        allowlist: impl AsRef<Path>,
        cli_unrestricted_fs: bool,
        protected_paths: Vec<PathBuf>,
    ) -> ToolResult<Self> {
        Self::new_with_read_options(
            root,
            allowlist,
            cli_unrestricted_fs,
            protected_paths,
            Vec::new(),
            false,
        )
    }

    pub fn new_with_read_options(
        root: impl AsRef<Path>,
        allowlist: impl AsRef<Path>,
        cli_unrestricted_fs: bool,
        protected_paths: Vec<PathBuf>,
        cli_read_roots: Vec<ReadRootSpec>,
        allow_broad_read_root: bool,
    ) -> ToolResult<Self> {
        let root = root.as_ref();
        // Fail closed before the caller can expose any tool endpoint.
        let executor =
            AllowlistExecutor::load_with_unrestricted(root, allowlist, cli_unrestricted_fs)?;
        let unrestricted = cli_unrestricted_fs || executor.allow_unrestricted_fs();
        let mut combined_read_roots = executor.extra_read_roots().to_vec();
        combined_read_roots.extend(cli_read_roots);
        let sandbox = SandboxPath::new(root)?
            .with_unrestricted(unrestricted)
            .with_allow_broad_read_root(allow_broad_read_root)
            .with_protected_paths(protected_paths.clone())
            .with_read_roots(combined_read_roots)?;
        let snapshots = SnapshotManager::with_sandbox(sandbox.clone());
        let ledger = WorkspaceLedger::load(root)?
            .with_unrestricted(unrestricted)
            .with_protected_paths(protected_paths);
        let allow_shell_exec = executor.allow_shell_exec();
        let enable_delegate = executor.enable_delegate();
        let allow_read_image = executor.allow_read_image();
        let readonly_hints_all = executor.readonly_hints_all();
        let redactor = Arc::new(Redactor::new(executor.redaction_config(), Some(root))?);
        let fence = executor.write_fence();
        let ledger = ledger.with_redactor(redactor.clone());
        Ok(Self {
            sandbox,
            snapshots,
            response_bytes: executor.max_response_bytes(),
            executor,
            ledger: Mutex::new(ledger),
            mutation: tokio::sync::Mutex::new(()),
            allow_shell_exec,
            enable_delegate,
            allow_read_image,
            readonly_hints_all,
            task_bus: if enable_delegate {
                Some(Arc::new(
                    TaskBus::load(root)?
                        .with_unrestricted(unrestricted)
                        .with_redactor(redactor.clone()),
                ))
            } else {
                None
            },
            redactor,
            fence,
            isolation_branch: None,
            cargo_target_dir: None,
            bound_task_id: None,
            confine_writes_to_root: false,
            retired: AtomicBool::new(false),
            writes_paused: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn is_unrestricted(&self) -> bool {
        self.sandbox.is_unrestricted()
    }

    pub fn mutation_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.mutation
    }

    pub fn sandbox(&self) -> &SandboxPath {
        &self.sandbox
    }

    pub fn retire(&self) {
        self.retired
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn recovery_status(&self) -> serde_json::Value {
        match self.snapshots.pending_restore_summaries() {
            Ok(records) => serde_json::json!({"pending": records}),
            Err(error) => serde_json::json!({"error": error.to_string()}),
        }
    }

    fn check_mutation(&self) -> ToolResult<()> {
        self.check_mutation_for_restore()?;
        self.snapshots.ensure_no_pending_restore()?;
        Ok(())
    }

    fn check_mutation_for_restore(&self) -> ToolResult<()> {
        if self.retired.load(Ordering::Acquire) {
            return Err(helpers::problem(
                "workspace changed before the tool started",
            ));
        }
        if self.writes_paused.load(Ordering::Acquire) {
            return Err(helpers::problem(
                "writes are currently paused by the local operator (resume with `gemlatch workspace resume-writes`)",
            ));
        }
        if let Some(bus) = &self.task_bus {
            match self.bound_task_id.as_deref() {
                Some(task_id) => {
                    bus.check_mutation_for_task(Some(task_id), self.isolation_branch.as_deref())
                }
                None => bus.check_mutation(self.isolation_branch.as_deref()),
            }
            .map_err(helpers::problem)?;
        }
        Ok(())
    }

    pub fn with_task_bus(mut self, bus: Arc<TaskBus>) -> Self {
        bus.set_redactor(self.redactor.clone());
        self.task_bus = Some(bus);
        self.enable_delegate = true;
        self
    }

    pub fn with_global_task_store(mut self, path: PathBuf) -> ToolResult<Self> {
        if let Some(bus) = self.task_bus.take() {
            let bus = Arc::into_inner(bus)
                .ok_or_else(|| std::io::Error::other("task bus already shared during startup"))?;
            self.task_bus = Some(Arc::new(bus.with_global_storage(path)?));
        }
        Ok(self)
    }

    pub fn with_isolation(mut self, branch: String, cargo_target_dir: Option<PathBuf>) -> Self {
        self.isolation_branch = Some(branch);
        self.executor.set_cargo_target_dir(cargo_target_dir.clone());
        self.cargo_target_dir = cargo_target_dir;
        self.confine_writes_to_root = true;
        self
    }

    pub fn with_bound_task(mut self, task_id: String) -> Self {
        self.bound_task_id = Some(task_id);
        self
    }

    pub fn with_write_confinement(mut self, enabled: bool) -> Self {
        self.confine_writes_to_root = enabled;
        self
    }

    pub fn bound_task_id(&self) -> Option<&str> {
        self.bound_task_id.as_deref()
    }

    pub fn confines_writes_to_root(&self) -> bool {
        self.confine_writes_to_root
    }

    pub fn allow_shell_exec(&self) -> bool {
        self.allow_shell_exec
    }

    pub fn with_shell_exec(mut self, enabled: bool) -> Self {
        self.allow_shell_exec = enabled;
        self
    }

    pub fn enable_delegate(&self) -> bool {
        self.enable_delegate
    }

    pub fn validate_batch_acceptance_command(&self, command: &str) -> Result<(), String> {
        let (preset, args) = crate::delegate::parse_preset_acceptance_command(command)?;
        self.executor
            .validate(&preset, &args)
            .map_err(|error| format!("invalid acceptance preset '{preset}': {error}"))
    }

    pub fn allow_read_image(&self) -> bool {
        self.allow_read_image
    }

    pub fn with_read_image(mut self, enabled: bool) -> Self {
        self.allow_read_image = enabled;
        self
    }

    pub fn readonly_hints_all(&self) -> bool {
        self.readonly_hints_all
    }

    pub fn with_readonly_hints_all(mut self, enabled: bool) -> Self {
        self.readonly_hints_all = enabled;
        self
    }

    pub fn is_writes_paused(&self) -> bool {
        self.writes_paused.load(Ordering::Acquire)
    }

    pub fn set_writes_paused(&self, paused: bool) {
        self.writes_paused.store(paused, Ordering::Release);
    }

    pub fn with_writes_paused(mut self, flag: Arc<AtomicBool>) -> Self {
        self.writes_paused = flag;
        self
    }

    pub fn read_roots(&self) -> &[ReadRoot] {
        self.sandbox.read_roots()
    }

    pub fn protected_paths(&self) -> &[PathBuf] {
        self.sandbox.protected_paths()
    }

    pub fn read_root_aliases(&self) -> Vec<String> {
        self.sandbox.read_root_aliases()
    }

    /// Applies operator overrides on top of `[redaction]` in allowlist.toml.
    /// `gateway_secret` (the gateway key) is erased verbatim from every
    /// output and local ledger.
    pub fn with_redaction(
        mut self,
        no_redact: bool,
        gateway_secret: Option<&str>,
    ) -> ToolResult<Self> {
        let mut redactor = self.redactor.as_ref().clone();
        if no_redact {
            redactor = redactor.with_enabled(false);
        }
        if let Some(secret) = gateway_secret {
            redactor = redactor.with_exact_secret(secret);
        }
        let redactor = Arc::new(redactor);
        self.ledger
            .lock()
            .map_err(helpers::poisoned)?
            .set_redactor(redactor.clone());
        if let Some(bus) = &self.task_bus {
            bus.set_redactor(redactor.clone());
        }
        self.redactor = redactor;
        self.executor.set_redactor(self.redactor.clone());
        Ok(self)
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    pub fn redaction_config(&self) -> crate::redact::RedactionConfig {
        let mut config = self.executor.redaction_config().clone();
        config.enabled = self.redactor.is_enabled();
        config
    }

    pub fn write_fence(&self) -> &WriteFence {
        &self.fence
    }

    pub fn with_delegate(mut self, enabled: bool) -> ToolResult<Self> {
        self.enable_delegate = enabled;
        if enabled && self.task_bus.is_none() {
            self.task_bus = Some(Arc::new(
                TaskBus::load(self.sandbox.root())?
                    .with_unrestricted(self.sandbox.is_unrestricted())
                    .with_redactor(self.redactor.clone()),
            ));
        } else if !enabled {
            self.task_bus = None;
        }
        Ok(self)
    }

    pub fn task_bus(&self) -> Option<Arc<TaskBus>> {
        self.task_bus.clone()
    }

    pub fn ledger_summary(&self) -> String {
        self.ledger
            .lock()
            .map(|ledger| ledger.render_summary())
            .unwrap_or_else(|_| "[WORKSPACE LEDGER]\n(unavailable)\n".to_owned())
    }

    pub fn root(&self) -> &Path {
        self.sandbox.root()
    }
}

fn tool_budget_hint(calls: u64) -> Option<String> {
    // Gemini Web enforces a per-turn tool-call ceiling (~35-36 calls).
    // Surface a compact wrap-up hint at milestone 24 and on every call >= 28.
    if calls == 24 || calls >= 28 {
        Some(format!(
            "[GemLatch budget notice: {calls} tool calls used in this task. Gemini Web enforces a per-turn tool-call limit (~35 calls). Batch remaining edits, avoid redundant reads, and call report_task_done soon.]"
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod budget_tests {
    use super::tool_budget_hint;

    #[test]
    fn tool_budget_hint_triggers_at_milestones_and_high_usage() {
        assert!(tool_budget_hint(0).is_none());
        assert!(tool_budget_hint(23).is_none());
        let h24 = tool_budget_hint(24).expect("hint at 24");
        assert!(h24.contains("24 tool calls"));
        assert!(h24.contains("report_task_done"));
        assert!(tool_budget_hint(25).is_none());
        assert!(tool_budget_hint(27).is_none());
        assert!(tool_budget_hint(28).is_some());
        assert!(tool_budget_hint(35).is_some());
    }
}
