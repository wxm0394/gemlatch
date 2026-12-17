# Architecture, Tools, Configuration & Security Reference

## Architecture & Modes

GemLatch is a single Rust binary (`rmcp` + `axum` + `tokio` + `syn` + `ignore`) that exposes a stateless Streamable HTTP MCP gateway (`2025-11-25` and `2025-03-26`) usable with **any codebase** (Python, TypeScript/JS, Go, Rust, C++, etc.). On `initialize`, `SERVER_INSTRUCTIONS` is automatically injected into the model context.

```mermaid
flowchart TD
    USR["Mode 1: Direct @mention chat in gemini.google.com"] -->|"Read / Patch / Verify / Rollback"| WEB
    AG["Mode 2: Host Agent (Claude Code / Cursor / Antigravity)"] -->|"gemlatch delegate (0 tokens waiting)"| BUS["Local Task Bus & Loopback Chrome CDP (127.0.0.1:9222)"]
    BUS -->|"Prompt + --ui-mode / --web-model gates"| WEB["Gemini Web (English UI / Developer Mode / Native Allow-Deny)"]
    WEB -->|"HTTPS Streamable HTTP POST /mcp/<256-bit-key>"| TUN["HTTPS Tunnel (ngrok / Cloudflare Tunnel)"]
    TUN -->|"127.0.0.1:3006 (loopback only)"| GW["gemlatch Gateway (SandboxPath / .mcp-trash / WorkspaceLedger)"]
    GW -->|"report_task_done -> <=3 KiB JSON + exit 0-7, 10-15"| AG
```

**Safe-by-Default opt-in switches** (default exposes **8 tools** locked to `--root`; disabled tools are hidden and direct calls return JSON-RPC `-32601`; `/health` reports `version`, `tools`, `shell_exec`, `delegate`, `read_image`, `extra_read_roots_count`, `redaction`, `isolation_lease`, `fs_mode`, `unrestricted_fs`; `gemlatch doctor` verifies `/health`, delegate mode, and Chrome CDP readiness):
- `--enable-shell-exec` (`allow_shell_exec = true`): exposes `shell_exec` (unrestricted OS shell, no rollback).
- `--enable-delegate` (`enable_delegate = true`): exposes worker tools `get_pending_task` and `report_task_done` plus host-only `batch_submit`, `batch_status`, `batch_wait`, and `batch_cancel` (`14` tools in safe mode; shell/read-image opt-ins add their own tools).
- `--enable-read-image` (`allow_read_image = true`): exposes the read-only `read_image` MCP tool (PNG/JPEG/WebP/GIF `ImageContent`). Kept opt-in because Gemini Web Developer Mode's cloud MCP bridge currently strips `ImageContent` blocks from MCP tool responses; use `gemlatch delegate --attach <FILE>` to send local images into Gemini Web's native vision pipeline, or enable `read_image` for MCP clients that render `ImageContent` directly.
- `--read-root <DIR|alias=DIR>` (`extra_read_roots` in `allowlist.toml`): repeatable external read-only directory allowlist for `workspace_snapshot`, `code_outline`, `code_search`, `batch_read`, `read_image`, and `delegate --attach` (`@alias/rel/path` display, never writable and never allowed as `shell_exec` / `acceptance_cwd`; startup rejects `/`, drive/UNC roots, `$HOME` unless `--allow-broad-read-root`, and any gateway control path).
- `--unrestricted-fs` (`allow_unrestricted_fs = true`): allows absolute/cross-directory paths across the 8 native tools and `shell_exec` (including cross-directory snapshots/rollback) while keeping `allowlist.toml` and `secret.key` hard-blocked.

## Built-in Tools (8 Default, up to 16 Opt-in)

| Tool | Annotation | Purpose & Guardrails |
|---|---|---|
| `workspace_snapshot` | `readOnlyHint: true` | `.gitignore`-aware tree (`depth=3`, `max_entries=500`), scoped `git status --short` / `git diff --stat`, and reserved `WorkspaceLedger` tail. Optional `include_preflight` adds Git, project manifest, and CI checks. |
| `code_outline` | `readOnlyHint: true` | `.rs` via `syn` AST (with syntax fallback) and `.ts/.tsx` via a pure-Rust lexical scanner. Reports 1-based start and end line ranges (`Lstart-Lend`) for declarations. The TS scanner covers top-level `interface/type/enum/class/function`, exported functions/components, and class methods, and skips bodies, `.d.ts`, `dist/`, and `node_modules/`. |
| `code_search` | `readOnlyHint: true` | Embedded `grep-searcher` + `ignore`; skips binaries & `target/`; supports regex, `glob`, `subpath`, `context` (default `2`), `max_hits` (default `60`). |
| `batch_read` | `readOnlyHint: true` | Up to `8` file ranges (`1`-based inclusive `L{n}:` lines + total lines) with a `sha256:<16hex>` header computed from the original bytes. Redacts text before slicing and truncates at complete lines with JSON continuation ranges (default `96 KiB` cap). |
| `git_diff` | `readOnlyHint: true` | Literal workspace `paths` with optional `staged`, `base_ref`, `context_lines`, `subpath`, and `max_bytes` (default `96 KiB`). Disables external diff/textconv, reports truncation file/hunk and untracked files, and adds `[SYMBOL SUMMARY]` for supported symbol changes. |
| `safe_patch` | `destructiveHint: true` | Two-phase atomic multi-file patch. Edits require an exact `old_str` count (`expect` defaults to `1`). Creates require `create: true`, empty `old_str`, omitted `expect`, and a new path. Optional `expected_sha256` enforces compare-and-swap (CAS) against the original bytes. The `allowed_write_globs` and `forbidden_paths` write fence applies to each edit, and edits that introduce redaction placeholders are rejected. Snapshots in `.mcp-trash/` precede atomic rename or `persist_noclobber` with failure compensation. Returns a `similar` unified diff. Optional `verify` runs a `read_only = true` preset in the same turn. |
| `scoped_exec` | `destructiveHint: true` | Direct `Command::new` execution of an `allowlist.toml` preset (no shell, metacharacters blocked, `18s` hard timeout, `kill_on_drop`, output capped at first `4 KiB` + last `12 KiB`). |
| `rollback_last` | `destructiveHint: true` | Atomically restores modified files' contents and permissions and deletes files created by the latest or specified `snapshot_id` from `.mcp-trash/` (supports cross-directory rollback in unrestricted mode with protected-path checks). |
| `shell_exec` | `destructiveHint: true` | **Opt-in (`--enable-shell-exec`).** Unrestricted PowerShell (default) or CMD; `subpath`, `60s` default / `300s` max timeout, UTF-8, process-tree kill, head/tail capture, JSON output; logged locally, no OS sandbox/rollback. |
| `read_image` | `readOnlyHint: true` | **Opt-in (`--enable-read-image`).** Reads PNG/JPEG/WebP/GIF inside `--root` or `extra_read_roots` (`@alias/rel/path`) with TOCTOU-safe bounded streaming (default `2 MiB`, cap `8 MiB`, bypasses `96 KiB` text cap), pure-Rust magic-byte & dimension parsing (rejects SVG/HTML/HEIC/BMP/text), sensitive-filename blocklist, returning `[text metadata, ImageContent]`. Note: Gemini Web currently strips MCP `ImageContent`; use `delegate --attach` for Gemini Web vision. |
| `get_pending_task` | `readOnlyHint: false` | **Opt-in (`--enable-delegate`).** First delivery claims a task after the required payload fits the response budget. Repeat calls read the active task. Accepts optional `task_id` for swarm routing (`GET /local/tasks/{id}` for observation). |
| `report_task_done` | `idempotentHint: true` | **Opt-in (`--enable-delegate`).** Submits summary, files, verification, risks, blockers and questions. Acceptance runs once per task and `acceptance_attempt` (default `1`). After a fix, pass `next_acceptance_attempt` as the next `acceptance_attempt`. |
| `batch_submit` | host-only, non-read-only | **Opt-in (`--enable-delegate`).** Validates and persists an inline batch manifest, then starts a detached scheduler. Task prompts must be inline, attachments are limited to `@name` references, and raw acceptance commands are rejected in favor of operator-configured `preset:` entries. Hidden from Gemini Web origins. |
| `batch_status` | host-only, read-only | Returns batch counts, item status/failures, checkpoint/report paths, stage metrics, and a bounded set of completed result previews. Hidden from Gemini Web origins. |
| `batch_wait` | host-only, read-only | Long-polls the next checkpoint state change using the prior `next_token`, with a 14s maximum per call so bounded result collection remains below the 20s tool deadline. Returns updated summary and completed results. Hidden from Gemini Web origins. |
| `batch_cancel` | host-only, non-read-only | Durably marks a batch cancelled and cancels its active tasks, optionally aborting their in-flight MCP calls. Hidden from Gemini Web origins. |

> **MCP Tool Schema Note (`task_id`)**: Worker tools advertise optional `task_id` for swarm routing and require it in swarm mode. Host-only batch orchestration tools intentionally omit it. Existing Gemini Web Custom MCP App users should refresh/re-save their Custom App once in Gemini Web Developer Mode before using `delegate-batch --max-parallel > 1`. JSON-object results, including errors, retain their text `content` block and also set MCP `structuredContent`.

## Configuration & Tool Specs (`allowlist.toml`)

Loaded from `--allowlist <path>` (or next to the binary). Startup **fails closed** if the allowlist resolves inside `--root`.

```toml
max_timeout_ms = 18000        # scoped_exec only; 18s hard cap unchanged
max_response_bytes = 98304    # optional; read-only default 96 KiB (workspace_snapshot/code_outline/code_search/batch_read)
allow_shell_exec = false      # default off; or --enable-shell-exec (independent of scoped_exec allowlist)
enable_delegate = false       # default off; or --enable-delegate
allow_unrestricted_fs = false # default off; or --unrestricted-fs
allow_read_image = false      # default off; or --enable-read-image
# extra_read_roots = []       # optional array or [extra_read_roots] alias = "DIR" table (read-only)
allowed_write_globs = []
forbidden_paths = []

[redaction]
enabled = true
block_sensitive_files = true
```

Shipped [`allowlist.toml`](../allowlist.toml) includes only non-mutating presets: `cargo_check` (`read_only = true`, `cargo check --message-format=short`, no extra args, valid `verify`), `cargo_test` (`cargo test`, extra args `^[a-zA-Z0-9_:\-]+$`, not a `verify` target), and `git_readonly` (`read_only = true`, `status/diff/log/branch` with `--no-ext-diff --no-textconv`, valid `verify`). Multi-language (`python`, `node`, `go`) and `writable` (`cargo_any`, `git_any` — 19 local subcommands, never snapshotted or valid `verify`) templates live in `examples/`. Shell executables (`cmd`, `powershell`, `pwsh`, `sh`, `bash`, `.bat`, `.ps1`, `.sh`) and metacharacters are rejected in `scoped_exec` presets only (not `shell_exec`).

- **`batch_read` continuation**: respects independent entry/hit/`8 MiB` file limits; ends truncated output with `[BATCH_READ_TRUNCATION]` + JSON `{"truncated":true,"max_bytes":98304,"resume":[{"path":...,"last_output_line":420,"remaining_start_line":421,"remaining_end_line":900,"total_lines":900}]}` (`last_output_line=null` if not started; oversized single line or insufficient metadata budget returns an explicit error).
- **`shell_exec`**: `{"command":"cargo test --workspace","subpath":"backend","shell":"powershell","timeout_ms":120000}`. `subpath` defaults to `.` (rejects `..` & symlink escape); `timeout_ms` defaults to `60000`, caps at `300000`, rejects `0` (guard adds `5s` cleanup grace vs `20s` for ordinary tools). Non-Windows PowerShell requires `pwsh`; `cmd` is Windows-only (Windows preserves a console for CMD encoding). Each stream retains first `8 KiB` + last `56 KiB` (`64 KiB` raw + omission marker) on valid UTF-8 boundaries; Windows Job Objects / Unix process groups terminate the whole tree and bound pipe draining. Last `10` records are stored in `.mcp-trash/state.json` (`recent_commands`) and invalidate prior checks — **do not put secrets in commands**.
- **`git_diff`**: `{"paths":["src/main.rs"],"staged":false,"base_ref":"HEAD","context_lines":3,"max_bytes":98304}`. Empty/omitted `paths` diffs the whole workspace (supports deleted tracked files); `context_lines` max `1000`; `max_bytes` range `1024..16777216`; disables external diff/textconv/color/renames and excludes generated/internal dirs; `[GIT_DIFF_TRUNCATION]` JSON reports file, last line/hunk, and remaining bytes.
- **TypeScript outline** uses a pure-Rust lexical scanner (no tree-sitter/C dependency) that skips comments, strings, templates, regexes, and JSX. It emits `file: Lstart-Lend signature | ...` with ranges starting at the declaration keyword or class method name, and uses `Lstart` for single-line declarations. It skips namespaces, interface members, destructured bindings, and arbitrary HOC aliases. Regex/JSX disambiguation is heuristic, and template/JSX nesting is capped at `64`.

## Compliance & Security Guardrails

GemLatch is **not** a private-API wrapper (`batchexecute`), cookie/token harvester (`SNlM0e` / OAuth), multi-account proxy pool, or DOM-injecting browser extension:

| Dimension | GemLatch Design |
|---|---|
| **Protocol Layer** | **Core MCP Gateway**: 100% official Streamable HTTP MCP (`rmcp` + native `readOnlyHint`/`destructiveHint` + Allow/Deny cards). **Optional `delegate` layer**: loopback-only Chrome CDP (`127.0.0.1`/`localhost`) for prompt input/polling — all tool calls still run over official MCP. |
| **Credentials & Concurrency** | **Zero credential touch** (never reads cookies/tokens/passwords); single personal signed-in Chrome/Edge profile (`scripts/start-chrome.ps1` falls back to `msedge.exe` with `gemlatch-edge-profile` and opens `https://gemini.google.com/app?hl=en`, while Google Account language English (US) remains required for `</> Developer Mode`); sequential by default (`--max-parallel 1`), with opt-in Swarm Mode (`1..=8`) and standalone `delegate --concurrent` using per-task CDP tab leasing and a serialized UI dispatch lock. |
| **Human-in-the-Loop Red Lines** | GemLatch uses the signed-in browser and leaves sign-in, CAPTCHA, and Allow/Deny actions to the user. A sign-in block, CAPTCHA, or visible confirmation card immediately returns code `4` (`needs_human`). `--approval-timeout-sec` is accepted for compatibility. Model rate limits return code `15` (`rate_limited`). |
| **Data Path** | Pure local binary, zero third-party relay or telemetry; direct traffic over your own HTTPS tunnel. |

1. **Mode Boundary & ToS Note**: Mode 1 (Local Coding Agent) uses **zero CDP / zero browser automation** and follows [Google's Custom Connected Apps docs](https://support.google.com/gemini/answer/17209137). Mode 2 adds local real-browser input assistance on top of official MCP; platform policies remain governed by Google's Terms of Service — use strictly with your own personal account for normal development.
2. **Sandbox & Auth**: mandatory `--root` by default (`fs::canonicalize`, parent-traversal & symlink/junction escape rejection; excludes `.git/`, `.mcp-trash/`, `target/`, `node_modules/`); constant-time 43-char URL-safe base64 `256-bit` key check (`/mcp/<key>`, `404` on unknown routes/keys, `16 MiB` `/mcp` body cap returning `413`).
3. **Local Control Plane Isolation**: refuses non-loopback `--host`; `/health`, `POST /abort`, and `/local/*` verify `ConnectInfo` loopback IP and local `Host`, returning `403` on any `CF-Connecting-IP`, `X-Forwarded-For`, `X-Forwarded-Host`, `X-Real-IP`, `True-Client-IP`, `Via`, `Forwarded`, or `Origin` header. If using a header-stripping reverse proxy, expose only `/mcp/*`.
4. **Trust Boundary & Control-File Protection**: `read_only = true` in `allowlist.toml` is an operator flag, not an OS container (`cargo check` can run `build.rs` — only point `--root` at trusted repos). Startup rejects `--allowlist` inside `--root` (`scripts/start.ps1` copies it to `$env:TEMP\gemlatch-allowlist.toml` when targeting the repo itself); `allowlist.toml` and `secret.key` stay hard-blocked even under `--unrestricted-fs`.
5. **Sentinel Hardening & Session Takeover**: `delegate` defaults to trusting only `report_task_done` MCP receipts (`GEMLATCH_DONE:` text lines are ignored unless `--allow-text-sentinel` is explicitly passed with matching `task_id` and no `--acceptance` commands configured). When Gemini Web `@` menus change, `--continue --tab-url "https://gemini.google.com/app/<id>"` provides a manual takeover escape hatch (strictly restricted to `gemini.google.com` origin, attaches only to an already-open CDP tab, saves to `delegate-session.json` for subsequent `--continue`, and keeps explicit `--ui-mode` / `--web-model` gates fail-closed). Selector overrides in `selectors.toml` support `mention_chip` alongside `mention_option` and `mode_button`.

## Task, report and recovery contracts

- A patch publishes its snapshot after writing all targets and the ledger. An interrupted patch takes priority in `rollback_last`. Check `snapshot_recovery.pending` in `/health` and the journal if a conflict is reported. A `compensated` or `blocked` receipt reports an error. Only `restored` confirms that a requested snapshot was restored.
- The gateway accepts task records up to 1 MiB and encoded command lists up to 128 KiB. Prompts carry `prompt_truncated_bytes` above the 64 KiB storage budget. `recon` and `review` accept descriptive criteria only. An interrupted `acceptance_pending` round requires inspection of the command effects before cancelling and resubmitting.
- Older managed tasks move to `tasks.archive/` beside the task store and remain queryable by task ID. Ordinary task history rotates after 20 terminal records. The compact managed report is capped at 1 MiB. `report_path` identifies the full report. `worker_error`, `report_copy_error` and isolation `preservation_error` describe execution and delivery separately. `delivery_incomplete` returns code `1` when an otherwise successful task needs recovery.
- Isolated Cargo builds use a private directory outside the checkout. GemLatch cleans it after worktree removal. `--share-cargo-target` explicitly selects the original build directory. The full recovery tree still includes ignored user files.

### Swarm Mode & Batch Orchestration

- **CLI & Checkpoints**: `gemlatch delegate-batch --batch-file <path> --max-parallel <1..=8>` (default `1`) supports `--resume <batch-id>`, `--base-ref <ref>`, `--export-patch-only`, and `--share-cargo-target`. Standalone `gemlatch delegate --concurrent` allows up to `8` concurrent tasks across separate host processes (write tasks require `--isolate`; incompatible with `--force`, `--continue`, and `--tab-url`). Inspect or abort batches with `gemlatch task batch-status [<batch-id>]` and `gemlatch task batch-cancel <batch-id> [--abort-inflight]`. Batch checkpoints persist at `.runtime/<port>/batches/<batch_id>.json`.
- Use `gemlatch task batch-status [<batch-id>] --summary` for task counts, status, pause details and report paths. The loopback endpoints `/local/batches` and `/local/batches/{batch_id}` accept `?summary=true`. Full history is limited to 16 MiB per response.
- Back up the whole batches directory. Redacted v2 manifests of at least 64 KiB are stored beside the progress JSON in `<sha256>.manifest`. Resume reads progress and the manifest separately and verifies their hash before scheduling. Older inline checkpoints remain readable.
- After sending, a worker can monitor the reply immediately. The next foreground dispatch observes the remaining stagger interval. Read-only replies with the expected closing delimiter get an early stability check followed by a fresh full-text check.
- **Manifest v2 Fields**: Top-level `max_parallel` (`1..=8`, default `1`) and `base_ref`; per-task `access: "read_only" | "write"`, `isolate`, `base_ref`, `export_patch_only`, `share_cargo_target`, `allow_write`, `forbid_write`, `depends_on`, and `exclusive_group` (while preserving `mode: "new" | "continue"`).
- **Batch Context & Metrics**: `defaults.context_files` supplies a bounded list and per-task `context_files` overrides it (an explicit empty list disables defaults). Paths are checked for traversal/real-path/symlink escapes in the effective task workspace before dispatch, then redacted and delivered within the existing preview budget. Reports/checkpoints expose `queue_wait_ms`, `cdp_dispatch_wait_ms`, `generation_ms`, `mcp_tool_calls`, `mcp_tool_time_ms`, `acceptance_ms`, and `total_ms`; batch reports aggregate them and record wall time.
- **Isolation & Safety Guarantees**:
  - Single `/mcp/{secret_key}` endpoint with mandatory `task_id` routing in swarm mode (worker tool schemas advertise optional `task_id`; refresh/re-save your Custom App once in Gemini Web Developer Mode before using `--max-parallel > 1`).
  - Host batch orchestration is restricted to non-Gemini-Web clients by both list filtering and call-time rejection; Gemini Web workers retain only task tools.
  - Fixed shared `base_head` pinned for the batch, with isolated worktrees enforcing write-root confinement even when `--unrestricted-fs` is enabled (`allow_unrestricted_fs = false` by default).
  - Automatic CDP tab leasing plus a browser UI dispatch lock to prevent concurrent prompt/upload collisions, per-task session files (`.mcp-trash/delegate-sessions/<task_id>.json`), and per-task leases, health tracking, and recovery.
  - `send_state_unknown` non-replay protection prevents automatic re-dispatch when a send operation's outcome is uncertain.
- **Platform Concurrency & Risk Disclaimer**: `--max-parallel` (default `1`, max `8`) and `--concurrent` are GemLatch's local engineering cap. Google does not guarantee or permit any specific multi-tab concurrency number; platform limits vary dynamically, and any rate limit (`15`), CAPTCHA, login prompt, or Allow/Deny card (`4`) pauses new batch dispatches for human handling.

## v0.6.0 tool contracts

- Set `include_preflight` on `workspace_snapshot` to include Git status, Cargo and Node lockfiles, Python and Go manifests, and CI workflow events. Each check reports its own warning. Checks can run locally without a shell. For release validation, use `tracejit-gate release --workspace <root>` with a clean checkout.
- `code_outline` includes ranges such as `L12-L30`. The symbol summary in `git_diff` uses `+`, `-`, `~`, and `!` for additions, removals, internal or private changes, and public API changes. `! -` marks a removed public symbol. Summaries cover up to 20 Rust/TS/TSX files, 256 KiB per version of a file, and three seconds. Untracked files still require `workspace_snapshot` and `batch_read`.
- `batch_read` includes a `sha256:<16hex>` prefix computed from the original file bytes. Pass the prefix or a full SHA-256 as `expected_sha256` on each `safe_patch` edit. Every edit in a batch compares against the file before the batch. New files use `create: true` with an omitted hash.
- `allowed_write_globs` and `forbidden_paths` constrain `safe_patch`. The global and active task scopes must both allow a write. A forbidden match takes precedence. `*` matches within a path component. Use `**` for descendants. `scoped_exec`, `shell_exec`, and acceptance commands execute with the gateway user's OS permissions.
- Default text redaction covers known credential patterns and the gateway key. JSON tools add `redacted_secrets` when matches are detected. Text tools return a separate notice. `[redaction].extra_patterns` adds regex rules and `[redaction].allow_paths` exempts fixture paths from sensitive filename checks. `--no-redact` disables pattern filtering for the invocation. The gateway key still receives literal filtering. Rollback snapshots preserve source bytes for exact restoration. Image pixels and native attachments are sent without content redaction.

### Isolation artifacts and complete delivery (v0.6.6)

An isolated task's `isolation` report object describes delivery and recovery separately. Task completion does not itself authorize worktree deletion. Old reports without the new fields remain readable; absent fields do not establish that an artifact was verified.

| Field | Meaning |
| --- | --- |
| `artifact_status` | `verified`: preservation and delivery checks completed; `empty`: the captured tree matches base; `worktree_retained`: preservation, history validation or delivery failed and automatic cleanup is blocked. |
| `retained_worktree` | Exact local path retained for recovery. Resolve `preservation_error`, stop the task worker, and explicitly retry recovery before removing it. |
| `preservation_error` | Redacted diagnostic reason for retention. A successfully saved raw artifact alone does not clear a delivery/history error. |
| `recovery_path`, `recovery_sha256` | Private full-worktree binary-capable patch and its SHA256. Includes ordinary ignored files and changes outside a subdirectory task's delivery scope. Runtime and snapshot-trash directories are excluded. |
| `delivery_patch_path` | Private binary-capable patch for the task's allowed directory scope, verified by applying it to an independent index initialized at base. `--export-patch-only` supports binary additions, modifications and deletions. |
| `patch_path`, `patch_applicable` | Redacted inspection patch and whether it can be applied as a text patch. `false` means inspection only: binary payload is omitted or text was redacted. Never use this path as recovery evidence when false. |
| `commit_sha`, `merge_command`, `delivery_tree` | A complete squash delivery commit with base as its sole parent, its cherry-pick command, and the verified result tree. Multiple existing commits and pending modifications are included. |

The delivery commit remains reachable through `refs/gemlatch/deliveries/<task_id>` without rewriting the task branch. Base must be an ancestor of HEAD and HEAD must still name the expected task branch. A merge in that ancestry is represented by the resulting scoped tree; divergent or unexpected branch state is retained and reported, not silently delivered. Apply `merge_command` in a clean receiving checkout with the expected base. For patch-only delivery, use `git apply --binary <delivery_patch_path>` against that base.

Raw recovery and delivery patches live under `.runtime/<port>/reports/recovery/<task_id>/`. These files may contain secrets. Unix task directories use 0700 and files 0600; Windows task directories remove inherited access and grant the current user SID access. Do not expose raw contents through MCP, paste them into reports, or upload them as diagnostics. Capture and replay also write ordinary Git objects, so the originating repository and its object database must share the same trusted local access boundary. Original artifacts and delivery refs are retained until explicit cleanup after confirmed recovery or delivery.

Before deletion, the gateway recaptures the current full tree, validates the durable cleanup receipt and SHA256, replays the raw patch, and compares the reconstructed tree. This check is repeated before cleanup retries. Exports above 8 MiB, failed writes, invalid artifacts, changed worktree contents and delivery validation failures retain the worktree. Fix the cause and retry recovery; deleting a manifest or changing only a report field never authorizes cleanup.

Compact JSON receipts prioritize `artifact_status` and complete recovery locations when other report fields exceed the output budget. Paths are never shortened into unusable partial values. If even a recovery path cannot fit, `recovery_details_omitted: true` explicitly marks the omission; consult the full saved report. Markdown output labels private recovery artifacts separately from inspection-only patches and shows retained-worktree state before narrative details.

### CDP transport budgets (v0.6.6)

A CDP connection permits at most 32 pending requests and a 32-entry outbound queue. Each outbound JSON request is encoded through a bounded writer with a 2 MiB limit, so queued serialized requests total at most 64 MiB. Incoming WebSocket messages and frames are limited to 16 MiB. Events have a separate 1 MiB wire-message limit and an eight-entry broadcast buffer (at most 8 MiB of source message content, plus parsed JSON overhead).

A full pending/dispatch queue fails immediately with `resource_limit`; it does not accumulate waiting requests. Oversized outgoing requests release their pending slot without closing the connection. Incoming message or event overflow returns a structured CDP `resource_limit` to pending calls and closes that connection. Timeout or cancellation removes pending entries; unsent cancelled entries are skipped by the writer. These transport limits do not limit the size of data deliberately retained by callers after successful responses.

<a id="v065-recovery-and-resource-policy"></a>
<a id="v066-recovery-and-resource-policy"></a>
## v0.6.6 recovery and resource policy

Snapshot recovery diagnostics in `/health` contain journal summaries (`snapshot_id`, `status`, `pending`, `journal_path`, `file_count`, and `error`). Health checks and mutation guards validate recovery journals without hashing workspace file contents. Detailed rollback receipts inspect actual file states when recovery is attempted.

`/health` includes `snapshot_recovery`, `managed_recovery`, and `lease_error`. Doctor fails its recovery check when these contain an unfinished or unreadable recovery record. A worker registers its process start identity and sends a heartbeat every five seconds; a 30-second heartbeat gap, execution deadline, or 900 seconds without task/tool progress triggers cancellation. Long acceptance is tracked separately from other tool activity and has a command-derived deadline capped at one hour plus 30 seconds. A live or uninspectable worker blocks cleanup. Recovery attempts are bounded to 120 seconds with persisted exponential retry delay capped at 300 seconds. Stop the identified stuck worker before retrying; an unrelated process with a positively different start identity does not own the lease.

`POST /local/tasks/{id}/recover` retries a retained task only after its recorded worker and in-flight calls have exited. It recollects and verifies artifacts, updates the report, and clears the lease only after safe cleanup. Terminal retained-task reports remain available to `wait`. Automatic recovery also retries artifact collection after a transient failure. Corrupt recovery metadata is surfaced and preserved for inspection rather than overwritten.

A kernel-owned workspace lock covers the original workspace and the active isolated root during a managed task, and is reacquired from persisted lease roots on gateway restart. A second gateway targeting an owned canonical root fails closed. Unrestricted access still follows its existing explicit trust boundary; the lock is not a general lock on every external path a shell command can access.

Rollback preflights the entire manifest, saves compensation, and journals each replacement. `restore_snapshot_detailed` and `rollback_last` report `restored`, `compensated` or `blocked`, with actual file states `before_restore`, `snapshot`, `conflict` or `unknown`. An interrupted/blocked restore is pinned against retention. Retry with the same snapshot ID first compensates the unfinished operation; a subsequent explicit call performs the requested restore. External edits that match neither recorded state block compensation. Historical manifests remain readable, but only new manifests carry original content hashes.

| Resource | Budget / retention |
| --- | --- |
| HTTP decoded/request body | 16 MiB; checked while reading/serializing |
| HTTP chunk framing | 20 MiB total wire, 8 KiB framing line, 64 KiB trailers |
| CDP | 16 MiB inbound message, 2 MiB outbound, 32 pending/queued requests; events 1 MiB and eight buffered entries |
| Task store / full report | 16 MiB each; oversized writes leave the previous record intact |
| Snapshot file / manifest / journal | 64 MiB per file; 4 MiB manifest/journal; 4096 entries |
| Ordinary task history | Latest 20 terminal unmanaged tasks; active and managed recovery references retained |
| Snapshot history | Latest 20 eligible snapshots; unfinished transactions pinned |
| Managed report admission | Reject new managed tasks at 4096 report-directory entries or 1 GiB stored content; current recovery is preserved |
| Private recovery patch | 8 MiB; larger exports retain the worktree |
| Acceptance commands | At most 16 per task; existing per-command timeout at most 600 seconds |

Managed report storage uses an admission threshold, not deletion of old recovery data. Archive only completed, unreferenced reports and confirmed-delivered raw recovery artifacts; never remove records referenced by a live lease or pending snapshot transaction. Managed task history remains until explicit operator archival and is protected by its byte budget. No automatic age-based deletion can remove the only recovery copy.
