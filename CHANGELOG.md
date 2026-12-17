# Changelog / 更新说明

## 0.7.1 (2026-12-16)

- **Batch / 批处理** — `batch_submit` now launches a detached background scheduler that keeps running after the CLI returns, with a per-batch stderr log and a `batch-state` token so `batch_wait` only wakes on real state changes. / `batch_submit` 现在启动独立后台调度器，CLI 返回后继续运行，并为每个批次保留 stderr 日志与 `batch-state` 令牌，`batch_wait` 只在状态真正变化时唤醒。
- **Batch / 批处理** — `batch_submit`, `batch_status`, `batch_wait`, and `batch_cancel` are only served to requests verified as local. Requests carrying proxy, tunnel, or browser-origin forwarding headers are rejected fail-closed, so a public `/mcp/<key>` endpoint cannot orchestrate host batches. / `batch_submit`、`batch_status`、`batch_wait` 与 `batch_cancel` 仅对已验证的本地请求开放。携带代理、隧道或浏览器来源转发头的请求一律拒绝，公网 `/mcp/<key>` 端点无法编排宿主机批次。
- **Observability / 可观测性** — Reports now include `metrics` with queue wait, CDP dispatch wait, generation, MCP tool call count and time, acceptance, and total durations for both tasks and batches. / 报告新增 `metrics`，包含任务与批次的排队等待、CDP 派发等待、生成、MCP 工具调用次数与耗时、验收及总时长。
- **Delegation / 委派** — `get_pending_task` now advertises `idempotentHint: true`. Gemini Web had shown a confirmation card before every call, which made `gemlatch delegate` exit with code `4` before any task could start. / `get_pending_task` 现在声明 `idempotentHint: true`。此前 Gemini 每次调用前都弹出授权卡，导致 `gemlatch delegate` 在任务开始前就以退出码 `4` 结束。
- **Delegation / 委派** — Detect a new reply even when Gemini Web's virtual scroller keeps the rendered `message-content` count flat at `10`. Long `--continue` chats no longer time out on `recon` / `review` after about ten turns. / 当 Gemini 虚拟滚动把渲染中的 `message-content` 数量稳定在 `10` 条时，也能识别新回复。长对话 `--continue` 在约十轮之后执行 `recon` / `review` 不再超时。
- **Delegation / 委派** — Fall back to zero-size message nodes and `textContent` when the Chrome window is minimized or hidden, where `innerText` is empty. / Chrome 窗口最小化或隐藏时 `innerText` 为空，此时回退读取零尺寸节点与 `textContent`。
- **Delegation / 委派** — Clear the Gemini Web input box before every dispatch, with or without an `@mention`, so an aborted attempt cannot leave a draft that pollutes the next chat. / 每次派发前都清空 Gemini Web 输入框（无论是否带 `@mention`），失败尝试不再留下污染下一次会话的草稿。
- **install-rule** — Add `--mode skill` to write an on-demand `SKILL.md` instead of an always-on rule. It costs no context in ordinary chats and only triggers on an explicit request. / 新增 `--mode skill`，写入按需触发的 `SKILL.md` 而非常驻规则。日常对话不占用上下文，仅在明确要求时触发。

### English Summary (0.7.1)

- `batch_submit` launches a detached background scheduler with per-batch stderr logs and a `batch-state` token, so `batch_wait` only wakes on real state changes.
- `batch_submit`, `batch_status`, `batch_wait`, and `batch_cancel` are served only to requests verified as local. Proxy, tunnel, and browser-origin forwarding headers are rejected fail-closed, so a public `/mcp/<key>` endpoint cannot orchestrate host batches.
- Reports include `metrics` with queue wait, CDP dispatch wait, generation, MCP tool calls and time, acceptance, and total durations for tasks and batches.
- `get_pending_task` advertises `idempotentHint: true`, so Gemini Web no longer shows a confirmation card that aborted every delegation with exit code `4`.
- New replies are detected even when the virtual scroller keeps the rendered reply count flat, so long `--continue` chats no longer time out on `recon` / `review`.
- Zero-size message nodes and `textContent` are used when a minimized or hidden window leaves `innerText` empty.
- The Gemini Web input box is cleared before every dispatch, so an aborted attempt cannot leave a draft behind.
- `gemlatch install-rule --mode skill` writes an on-demand `SKILL.md` instead of an always-on rule.

## 0.7.0 (2026-12-16)

- **Swarm Mode — 蜂群并发模式（最高 8 路并发）**：
  - **单任务独立并发与增量唤醒（`gemlatch delegate --concurrent`）**：支持主 Agent（Antigravity / Claude Code / Cursor）并行拉起多个独立后台委派，任意一个任务完工即立刻返回并唤醒主 Agent 推进下一步，其余任务继续后台运行，消除批处理木桶效应（并发写任务强制 `--isolate`，与 `--force` / `--continue` / `--tab-url` 互斥）。
  - **批量 DAG 蜂群编排（`gemlatch delegate-batch --max-parallel 1..=8`）**：默认保持串行 `1`，显式开启并发后支持 Manifest v2 声明式 `depends_on` DAG 依赖、`exclusive_group` 互斥组、`access` 读写分层与 `allow_write` 重叠预检；并发写任务自动固定同一共享 `base_head` SHA 并检出各自独立 `git worktree`，即便在 `--unrestricted-fs` 下仍强制锁定写入根围栏。
  - **单一 MCP 端点多任务路由**：全量 MCP 工具 schema 新增可选 `task_id` 参数，蜂群/多活跃任务模式下强制按 `task_id` 精确绑定专属 `AgentTools` 与任务总线上下文，缺失或不匹配 fail-closed，彻底杜绝跨任务串线（**升级提示**：老用户在启用蜂群模式前需回 Gemini Web Developer Mode 刷新并重新保存一次 Custom App）。
  - **跨进程 CDP 标签页原子租约与前台派发互斥锁（`cdp_lease`）**：自动复用空闲 `/app` 页或通过 CDP `/json/new` 自动开新页并加跨进程文件锁；仅把选模式/模型/`@mention`/发送短阶段串行化并错峰（`GEMLATCH_SWARM_STAGGER_MS`，默认 `2000ms`），发送后全部标签页真正并行生成与并行调用 MCP 工具；会话按任务隔离至 `.mcp-trash/delegate-sessions/<task_id>.json`。
  - **检查点断点续跑与防重放安全**：批次断点落盘于 `.runtime/<port>/batches/<batch_id>.json`（≥64 KiB 清单外置 `<sha256>.manifest` 并校验哈希），新增 `--resume <batch-id>`、`gemlatch task batch-status [<batch-id>] [--summary]` 与 `gemlatch task batch-cancel <batch-id> [--abort-inflight]`；遇限流（`15`）、CAPTCHA、登录门或 Allow/Deny 卡（`4`）立即暂停新派发并保全已完成结果；发送结果不明记录 `send_state_unknown` 永不自动重发。
- **Gemini Web `@mention` v2 与前端 DOM 适配加固**：拆分 `prepare_prompt` / `submit_prepared_prompt` 并增强 `@mention` 选项与 chip 识别、光标收拢及脱敏诊断；`selectors.toml` 支持 `mention_chip` / `mention_option` 覆盖，并新增离线回归固件 `tests/gemini_mention_fixtures.js`。
- **Windows Edge 自动回退与英文界面默认入口**：`scripts/start-chrome.ps1` 默认打开 `https://gemini.google.com/app?hl=en`，未找到 Chrome 时自动回退到 Microsoft Edge（`msedge.exe`）并使用独立 `gemlatch-edge-profile`，同步更新 `gemlatch doctor` 提示。
- **派单脚本全面同步**：`examples/dispatch-delegate.ps1` 与 `examples/dispatch-delegate.sh` 新增 `-Concurrent` / `--concurrent`、`-MaxParallel` / `--max-parallel`（`1..=8`）、`-Resume` / `--resume`、`-BaseRef`、`-ExportPatchOnly`、`-ShareCargoTarget` 与 `-TaskReasoning` 支持，且默认 `$WebModel` 为空以免覆盖按难度/任务项选择的模型策略。

### English Summary (0.7.0)

- **Swarm Mode (up to 8 concurrent workers, default `1`)**:
  - **Standalone incremental concurrency (`gemlatch delegate --concurrent`)**: lets host agents launch multiple independent background delegations in parallel and proceed immediately as each task finishes while siblings keep running (`--isolate` required for concurrent writes; incompatible with `--force`, `--continue`, and `--tab-url`).
  - **Declarative DAG batch swarm (`gemlatch delegate-batch --max-parallel 1..=8`)**: Manifest v2 adds `depends_on`, `exclusive_group`, `access: "read_only" | "write"`, overlap preflight checks, pinned shared `base_head`, isolated worktrees with forced write-root containment (even under `--unrestricted-fs`), and read-only enforcement.
  - **Single `/mcp/<key>` multi-task routing**: all MCP tool schemas accept optional `task_id` (mandatory in concurrent mode) to bind every call fail-closed to its per-task `AgentTools` context. Existing users should refresh/re-save their Custom App once in Gemini Web Developer Mode before using concurrent mode.
  - **Cross-process CDP tab leasing & UI dispatch lock (`cdp_lease`)**: atomic per-target leases, automatic `/json/new` tab creation, serialized short foreground dispatch with stagger (`GEMLATCH_SWARM_STAGGER_MS`, default `2000ms`), and per-task sessions under `.mcp-trash/delegate-sessions/<task_id>.json`.
  - **Checkpoints, resume & non-replay safety**: durable batch checkpoints under `.runtime/<port>/batches/<batch_id>.json` (external `<sha256>.manifest` with hash verification for >=64 KiB manifests), `--resume`, `gemlatch task batch-status [--summary]`, `gemlatch task batch-cancel`, immediate pause on rate limits (`15`) / human blocks (`4`), and `send_state_unknown` non-replay protection.
- **Gemini Web `@mention` v2 hardening**: split prompt preparation/submission, stronger mention option & chip verification, sanitized diagnostics, `mention_chip` selector override, and `tests/gemini_mention_fixtures.js`.
- **Windows Edge fallback & English entry URL**: `scripts/start-chrome.ps1` defaults to `https://gemini.google.com/app?hl=en` and falls back to Microsoft Edge with `gemlatch-edge-profile` when Chrome is absent.
- **Dispatch script parity**: `examples/dispatch-delegate.ps1` and `.sh` support `--concurrent`, `--max-parallel 1..=8`, `--resume`, isolation flags, and `--task-reasoning` with empty default web model.

## 0.6.8 (2026-12-15)

- **Patch recovery / 补丁恢复** — Journal writes before replacement, preserve concurrent edits during recovery and report blocked or compensated operations as errors. / 逐文件记录写入进度，恢复时保留外部编辑，遇到冲突或已补偿时返回错误。
- **Acceptance / 任务验收** — Deduplicate completion requests by task and attempt. After a fix, pass the returned `next_acceptance_attempt` as `acceptance_attempt`. / 按任务和轮次去重，修复后用返回的下一轮编号重新验收。取消旧任务只影响该任务。
- **Delegation / 委派** — Verify the selected app, reconcile reports with final task state, archive older managed tasks and stop batches on rate limits. / 发送前确认应用，统一任务与报告终态，归档较早的托管任务，遇限流停止批次。
- **Workspace / 工作区** — Reuse file reads within a request, show long-line matches and include committed and untracked changes in review decisions. / 同一请求复用文件读取结果，显示长行命中位置，审查时纳入已提交和未跟踪的改动。

## 0.6.7 (2026-12-13)

- **Task 模式推理强度选择 / Task-mode reasoning selection**: When Task mode is selected without a configured web model, choose `Hydrogen` / `Everyday help` or `Neon` / `Deeper analysis` from task text. Use `--task-reasoning auto`, `everyday`, or `deep` to choose or override the level. Delegate batches accept the same setting in defaults or individual tasks. / 选择 Task 模式且未配置网页模型时，根据任务文本自动选择 `Hydrogen` / `Everyday help` 或 `Neon` / `Deeper analysis`；可通过 `--task-reasoning auto`、`everyday` 或 `deep` 指定或覆盖档位。批处理支持全局默认值和单项设置。
- **Fail-closed model selection / 模型选择失败即拒发**: Reasoning settings select and verify the requested Task mode model before prompt insertion. Automatic selection uses local text heuristics and may not match every task's needs; explicit levels override it. / 推理强度设置会在插入任务文本前选择并验证对应的 Task 模型。自动判断基于本地文本规则，复杂度判断可能不完全符合预期，可显式指定强度覆盖。

## 0.6.6 (2026-12-12)

- **Verified recovery artifacts / 恢复产物完整性**: Preserve complete text and binary patches in protected local storage, verify hashes, and replay against the recorded base before worktree cleanup. Failed, incomplete, or oversized exports retain the worktree and report its location. / 清理隔离工作树前保存完整文本与二进制补丁，校验哈希并对记录的基线重放；无法证明可恢复或导出超限时保留工作树并报告位置。
- **Recoverable rollback / 可恢复回滚**: Preflight every target and backup, persist compensation and replacement progress, and recover after partial failure or process interruption. Pending restores block other mutations; retry the same snapshot ID to compensate, then explicitly retry to restore. / 全量预检目标与备份，持久化补偿副本和逐文件进度；未完成恢复阻止其他写入，同一快照首次重试完成补偿，再次显式重试执行回滚。
- **Complete scoped delivery / 完整范围交付**: Squash the full result from the task base, including multiple task commits and pending changes, into the delivered commit. / 交付提交覆盖任务基线以来的完整结果，包括多次任务提交与尚未提交的改动，并检查任务范围。
- **Task lifecycle / 任务生命周期**: Track worker identity, heartbeat, completed-tool progress, and acceptance independently; persist bounded recovery retries and expose failures through health/doctor. Workspace ownership is enforced across gateway instances; retained tasks remain readable through `wait` and support explicit recovery. / 分别追踪进程身份、心跳、工具进度与验收状态，恢复失败可诊断并限时重试；跨网关保护工作区所有权，保留工作树的终态任务仍可读取报告并显式恢复。
- **Resource budgets / 资源预算**: Bound HTTP/CDP transport, queues, task stores, reports, and snapshot I/O. Oversized writes preserve previous valid records; storage admission limits preserve referenced recovery data. / 对传输、排队、持久化及快照读写设置预算，超限写入保留旧有效记录，容量门禁不删除仍被引用的恢复数据。
- **Dependency security / 依赖安全**: Update `serde_json` for its advisory fix, replace unmaintained `chrono` with a compatible Jiff timestamp layer, update withdrawn dependencies, and add advisory/yank checks and JSON crash regressions. Source builds require Rust 1.96+. / 升级 JSON 安全修复，使用兼容历史时间戳的 Jiff 替换停止维护的 chrono，更新撤回版本并持续检查依赖；源码构建要求 Rust 1.96+。
- **Release validation / 发行验证**: CI and release share quality gates for the same commit. Windows, Linux, and macOS release jobs require final-archive extraction and native smoke receipts before checksums, provenance, and publication. / CI 与发行复用同提交质量门禁，三平台最终归档须解压并在原生环境冒烟验证，之后才生成校验和、溯源证明并发布。
- **Compatibility and setup / 兼容与设置**: Inherit the published v0.6.5 Chat/Task switching fix. The English README remains primary, with Chinese documentation alongside it; setup highlights an English (US) Gemini interface as the main prerequisite while explaining that account eligibility still affects availability. / 继承已发布 v0.6.5 的模式切换修复，保留英文主 README 与中文说明，突出 English (US) 界面前提及账号可用性条件。

Real delegation with the released binary in a fresh Gemini session remains to be confirmed manually. / 发布二进制在新 Gemini 会话中的真实委派仍待人工确认。

## 0.6.5 (2026-12-12)

### 🐛 Gemini Task 模式自动切换修复

- **统一模式控件发现与激活态识别**：模式探测和切换定位共用语义控件发现逻辑，支持按钮、ARIA button/tab/menuitem/option、可访问名称与显式 mode data 属性；激活态识别 `aria-pressed`、`aria-selected`、`aria-current` 和明确 class token，并排除导航、历史消息、隐藏及禁用控件。
- **发送前确认切换状态**：切换目标优先取自输入区所属主区域；每轮重新发现控件，并在 CDP 点击或 DOM click 回退后重新探测。找不到或无法确认 Task 时仍以退出码 `13` 拒发。
- **回归与说明**：新增基于真实 `/devmode` DOM 的脱敏 fixture、控件发现回归及有状态 CDP 委派测试，断言切换发生在插入任务文本之前；委派指南补充控件兼容范围和 `mode_button` 自定义选择器示例。
- **线上验收状态**：源码与自动化回归通过；已检查专用 Chrome 的 `/devmode` 控件结构。已发布二进制在新会话中的真实 Chat→Task 委派仍待人工验收。

## 0.6.4 (2026-12-11)

### 🐛 Unix 进程组收尾清理兼容性修复（Issue [#9](https://github.com/DicSeek/gemlatch/issues/9)，PR [#10](https://github.com/DicSeek/gemlatch/pull/10)，感谢 [@iknow2do](https://github.com/iknow2do) 定位与反馈）

- **Unix `TreeGuard::terminate()` 非致命错误处理**：先通过 `self.process_group.take()` 清理进程组状态，防止异常路径遗留状态并在 `Drop` 时重复 `kill`；将 `libc::EPERM` 与 `libc::ESRCH` 统一归类为可忽略的非致命信号错误（`is_ignorable_kill_errno`），修复 macOS 上 `scoped_exec` 启动 Chrome 等派生产物后在进程组收尾 `kill(-pgid, SIGKILL)` 阶段触发 `Operation not permitted (os error 1)` 的问题。
- **进程结果保护与测试覆盖**：`run_with_capture()` 末尾的 `tree.terminate()` 改为 best-effort 清理（`let _ = tree.terminate();`），避免收尾清理失败吞掉子进程已取得的退出码与标准输出/错误；补充 Unix 平台 `kill_errno_classification` 与 `terminate_clears_process_group` 单元测试，Windows/Linux/macOS CI 全部通过。

## 0.6.3 (2026-12-11)

### 🔒 安全加固与 Windows 隔离工作树兼容性修复

- **非隔离只读任务（`recon` / `review`）服务端强制门禁**：
  - 将 `TaskBus::can_mutate_isolation` 统一收拢为 `TaskBus::check_mutation(isolation_branch)`，在 `AgentTools::check_mutation` 中对非隔离模式同样校验当前活跃委派任务模板；当 `recon` 或 `review` 任务处于未终态时，服务端直接拦截 `safe_patch`、`rollback_last`、`scoped_exec` 与 `shell_exec`，仅保留只读工具可用（无活跃委派任务或任务进入终态后恢复原有行为）。
  - 在 `TaskBus::submit_task_at` 中禁止只读模板（`recon` / `review`）配置 `allowed_write_globs` 或 `forbidden_paths`，提前拦截矛盾的任务写入规则配置。
- **Windows 运行时目录校验与隔离工作树缓存加固**：
  - 在 `runtime_state::make_directory` 的 Windows 分支显式拦截 `FILE_ATTRIBUTE_REPARSE_POINT`（`0x0400`），同时在已逐级拒绝重解析点的前提下对规范路径比较忽略 ASCII 大小写差异，避免 NTFS 大小写保留特性误触发 `"runtime directory resolves through a link"`。
  - `worktree::cache_dir` 支持 `GEMLATCH_WORKTREE_CACHE` 绝对路径环境变量覆盖，并将 `delegate_e2e` 的 `GatewayGuard` 测试夹具隔离到各自临时目录，避免测试污染宿主 `%LOCALAPPDATA%\gemlatch\worktrees`。
- **验证与测试覆盖**：补强非隔离只读拦截全工具异步回归测试与 Windows Junction 拦截单测，`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 与 `cargo test --locked`（241 项测试）全部通过。

## 0.6.2 (2026-12-10)

### 🐛 委派链路与 Gemini Web 前端兼容修复（Issue [#7](https://github.com/DicSeek/gemlatch/issues/7)，感谢 [@divingyu](https://github.com/divingyu) 详尽实测与绕过方案反馈）

- **渲染安全的只读 Nonce 定界符**：`result_delimiters` 由 `<<<GL_RESULT_{nonce}>>>` / `<<<END_GL_RESULT_{nonce}>>>` 改为纯文本标记 `[[[GL_RESULT_{nonce}]]]` / `[[[END_GL_RESULT_{nonce}]]]`，避免被 Gemini Web 渲染/过滤管线当作 HTML 标签剥离为 `<<>>` 而导致 `--template recon` / `review` 与 `--cross-review` 失败（exit `7`）。
- **只读分支 `GEMLATCH_DONE` 兜底与正文容器优选**：`watchdog_loop` 的 `read_only` 分支新增共享 `matching_sentinel` / `finish_with_sentinel` 兜底，在显式开启 `--allow-text-sentinel` 且 `task_id` 匹配时正常收口（未开启或 `task_id` 不匹配仍 fail-closed）；同时将 `DomSelectors::default().assistant_message` 中 `message-content` / `.model-response-text` 排在 `model-response` 之前，避免 Task 模式的 `Complete` / `Gemini said` 等外层 UI 文本污染正文与末尾 `?`/`？` 判定。
- **`--web-model` 禁用项过滤与多候选依次回退**：`list_visible_model_option_states` 与 `locate_model_option_point` 过滤 `disabled`、`aria-disabled="true"` 及禁用子按钮，点击前执行 `scrollIntoView` 并等待菜单项透明度/坐标稳定后统一发送受信任 `Input.dispatchMouseEvent`；`ensure_web_model_candidates` 按优先级依次尝试所有匹配候选并在失败后清理菜单回退下一候选，仅在观测到菜单选项后回退认可已激活的低优先级候选，`ensure_web_model` 复用同一路径。
- **冷启动 `interactive` 与 CDP 点击超时加固**：`prepare_and_send` 在 `readyState == "interactive"` 下即使携带 `--ui-mode` / `--web-model` 门禁也要求连续 2 次探针就绪；`CdpClient::mouse_click` 与 `click_point` 的 `Input.dispatchMouseEvent` 超时放宽至 `10s`，并对非变更型 `mouseMoved` 增加瞬时超时单次重试。
- **验证与测试覆盖**：全量 `cargo test --locked` 增至 236 项并配合 18 项 DOM 探针固件测试，在真实 Chrome CDP 9222 上完成 `--template recon --ui-mode task --web-model "Carbon,Neon,Hydrogen"` 端到端实测通过。

## 0.6.1 (2026-12-10)

### 🐛 稳定性与边界问题修复

- **隔离工作树跨审查报告持久化**：修复 delegate --isolate --cross-review 时二审完整报告落盘在临时 worktree 中、清理后 eview_report_path 失效的问题；受管租约下的 cross-review 子任务现统一将完整报告持久化到 .runtime/<port>/reports/<task_id>.json。
- **崩溃后台 Worker 立即回收租约**：Lease::orphaned() 在已登记 worker_pid 退出后立即返回 	rue，在下一个监控周期内释放工作区锁，无需干等整段租约超时；未登记 worker_pid 的租约继续按 expires_at 过期回收。
- **--no-redact 保留超长截断输出**：调整 Redactor::filter_process，关闭脱敏时不再因网关精确密钥存在而整体省略超长截断流，保留截断内容并继续擦除精确网关密钥。
- **目录遍历单文件容错**：code_outline 与 code_search 在遍历中遇到单个文件无法解析时记录 [walk warning] 并继续扫描其余文件，不再直接中止整次扫描。
- **脚本与说明对齐**：scripts/start.ps1 与 scripts/e2e-verify.ps1 纳入可选 ead_image 工具计数（8–12）与只读标注校验；llowlist.toml 注释与网关指令补齐 extra_read_roots 对 code_outline 的支持说明，并同步收录 0.6.0 后的中英文文档润色。

## 0.6.0 (2026-12-10)

### ✨ 默认密钥脱敏、隔离与后台委派、符号差异与工作区预检

- **保留协议结构的密钥脱敏（`[redaction]`）**
  - 默认在文本切片和 JSON 序列化前过滤凭据，`batch_read` 保留原始行号和续读区间。发现凭据时，JSON 响应包含 `redacted_secrets` 计数，文本工具通过独立的 MCP 内容块提示脱敏。
  - 默认拦截 `.env*`、`id_rsa*`、`*.pem`、`*.key` 等敏感文件。`allow_paths` 可为指定路径豁免敏感文件名检查，`extra_patterns` 可添加凭据匹配规则。`--no-redact` 只关闭本次网关运行的模式匹配，网关密钥仍按字面值过滤。
  - 脱敏覆盖 MCP 工具输出、委派上下文、验收输出、工作区账本 `state.json`、任务状态 `tasks.json`，以及 `.runtime/<port>/reports/` 中的报告和导出补丁。`safe_patch` 拒绝写回新增的 `[REDACTED` 占位符。
- **外部只读根目录、写入围栏与乐观并发控制**
  - `--read-root <alias=DIR>` 扩展到 `workspace_snapshot`、`code_outline`、`code_search` 和 `batch_read`。以路径所属的根目录为基准过滤保留路径，`code_outline` 也按该根目录跳过 `dist` 目录。读取外部根目录时，`workspace_snapshot` 跳过主仓库的 Git 状态和差异统计。
  - `safe_patch` 同时应用 `allowlist.toml` 和当前任务的 `allowed_write_globs` / `forbidden_paths`，禁止规则优先。派单时用 `--allow-write` / `--forbid-write` 收紧任务范围。Windows 和 macOS 上匹配忽略大小写，`*` 仅在单个 `/` 分隔的路径组件内匹配，`**` 可匹配下级目录。
  - `batch_read` 的 `sha256:<16hex>` 文件头取自原始文件字节。`safe_patch` 的 `expected_sha256` 可接收这 16 位十六进制值或完整 SHA-256。比较并交换（CAS）在整批写入前检查修改前的原始字节，同一文件的多项修改使用同一原始值。哈希不匹配时整批拒绝。
- **仓库外隔离、后台委派与模型限流**
  - `delegate --isolate` 在仓库外的系统缓存目录创建 Git worktree，从 `HEAD` 或 `--base-ref` 检出。`--share-cargo-target` 可复用原仓库的 Cargo 构建目录。网关同时只持有一个隔离租约，冲突的派单或工作区切换返回 `409 workspace_conflict`。
  - 成功的隔离提交写入 `gemlatch/<task_id>`，报告返回 `isolation_branch`、`commit_sha` 及 `merge_command` 中的 `git cherry-pick` 命令。`--export-patch-only` 导出补丁。失败改动保存在 `.runtime/<port>/reports/<task_id>.failed.patch`，含脱敏占位符的补丁仅供检查。
  - `delegate --detach` 派单后返回任务 ID 与后台 worker PID。`gemlatch wait <task_id>` 通过本机回环接口只读等待并获取持久化报告，主代理等待期消耗 `0` Token。worker 崩溃后，网关回收孤立租约、保存可用的失败补丁并恢复原工作区。
  - 页面探针区分 `captcha_required` 和 `rate_limited`。CAPTCHA 交由人工处理（退出码 `4`，`needs_human`），模型限流返回退出码 `15`（`rate_limited`）和 `retry_after_sec`。全局模型冷却状态持久化在网关运行目录中，跨工作区保留，后续派单会跳过冷却中的 `--web-model` 候选项。
- **纯 Rust 声明行范围、符号差异与工作区预检**
  - `code_outline` 使用 Rust `syn` 和 TS/TSX `Parser` 输出从 1 开始计数的声明行范围 `Lstart-Lend`，单行声明显示为 `Lstart`。解析无 C 依赖。
  - `git_diff` 为 Rust、TS 和 TSX 生成带预算的 `[SYMBOL SUMMARY]`。`+` 表示新增，`-` 表示移除，`~` 表示内部实现或私有签名变更，`!` 表示公开 API 签名变更，`! -` 表示移除公开符号。摘要上限为 20 个文件、每个文件版本 256 KiB 和 3 秒。
  - `workspace_snapshot(include_preflight=true)` 无需调用 shell 即可确定性地检查 Git 状态、Rust 和 Node 的清单及锁文件、Python 和 Go 的清单，以及 CI 工作流触发条件。单项失败会报告警告，其余检查继续。
- **文档、派单模板与验证**
  - 中英文 `README` 新增配套项目表，介绍 GemLatch、OrchRuntime、tracejit 和 mergetx。工具参考、委派指南和安装说明同步更新。
  - `examples/dispatch-delegate.{ps1,sh}` 透传隔离、后台执行和任务级写入围栏参数。对仓库子目录派单并配置验收时，脚本用仓库相对路径设置 `acceptance_cwd`，使验收在隔离工作树的对应子目录执行。`examples/delegation-rule*.md` 和 `gemlatch install-rule` 生成的中英文规则同步加入退出码 `15`（`rate_limited`）。
  - `read_image` 继续通过 `--enable-read-image` 选配，适用于支持 MCP `ImageContent` 的客户端。Gemini 网页端本机图片输入使用 `delegate --attach`。
  - 发布归档纳入 `NOTICE`，macOS 构建显式使用 Apple Silicon 的 `aarch64-apple-darwin` 目标。`Cargo.lock` 未引入新 crate，`globset` 和 `sha2` 由传递依赖提升为直接依赖。227 项自动化测试通过。

## 0.5.2 (2026-12-09)

### ✨ 本机图片与文档多模态支持、三态只读白名单与 Gemini Web 线上稳定性关键修复

- **模式二原生附件通道（`gemlatch delegate --attach <FILE>` / `--attach-any`）**：
  - 支持在委派任务时通过 Chrome CDP 原生上传本机图片（PNG/JPEG/WebP/GIF 等）、PDF、文本与多文件附件直达 Gemini Web 视觉管线，兼容 `@alias/rel/path`、工作区相对路径与绝对路径，同步接入 `delegate-batch` 清单（`attach` / `attach_any`）及 `examples/dispatch-delegate.{ps1,sh}`（`-Attach` / `-AttachAny`、`--attach` / `--attach-any`）。
  - **Fail-Closed 安全白名单**：默认仅允许 `workspace_root ∪ extra_read_roots` 内、`<= 20 MiB` 的普通文件，禁止 `..` 穿越与符号链接逃逸，默认拦截敏感文件名（`.env*`、`id_rsa*`、`id_ed25519*`、`id_ecdsa*`、`id_dsa*`、`*.pem`、`*.p12`、`*.key`），且始终禁止受保护网关控制文件（`allowlist.toml`、`secret.key`、`current-mcp-url.txt`、`.runtime` — 即使传入 `--attach-any`）；自动剥离 Windows `\\?\` 前缀以兼容 Chrome `DOM.setFileInputFiles`。
  - **高可靠上传与就绪校验**：优先采用 `Page.setInterceptFileChooserDialog` + 两步菜单受信任点击触发 `Page.fileChooserOpened`（任何退出路径均保证关闭拦截），并内置 `DOM.getDocument` → `DOM.querySelector` 回退与 `selectors.toml` 覆写（`upload_button` / `upload_menu_item` / `file_input` / `attachment_preview`）；发送 Prompt 前强制等待预览芯片就绪（无加载动画、图片 `complete && naturalWidth > 0`、无配额/错误弹窗，可通过 `GEMLATCH_ATTACH_TIMEOUT_SEC` 配置），失败直接返回确定性错误码（`1` / `12`），绝不静默丢附件继续发消息。
- **三态 `SandboxPath` + `extra_read_roots` 只读目录白名单 + Opt-in `read_image` MCP 工具**：
  - 彻底解耦读写与执行路径边界：`resolve_existing_in_root` 严锁 `--root`（供 `shell_exec`、`git_diff`、`safe_patch`、`acceptance_cwd` 使用），`resolve_existing_readable` 支持 `--read-root <DIR|alias=DIR>` 与 `allowlist.toml` 中 `extra_read_roots`（数组或 `[extra_read_roots]` 别名表），`resolve_for_write` 严禁写入外部只读目录；启动阶段 fail-closed 拒绝不存在目录、`/`、`C:\`、`$HOME`（除非显式 `--allow-broad-read-root`）及覆盖网关控制目录的配置；`/local/workspace` 热切完整保留 CLI 标志，并仅向本机回环暴露 `read_roots` 与 `protected_paths`。
  - 新增标准 MCP 2025-11-25 多 `ContentBlock` 支持与 opt-in 只读工具 `read_image`（`--enable-read-image` / `allow_read_image = true`，`readOnlyHint: true`，默认 `2 MiB` / 硬顶 `8 MiB` TOCTOU 安全流式限读，纯 Rust 魔数校验与 PNG/JPEG/WebP/GIF 宽高解析，拒收 SVG/HTML/HEIC/BMP/文本，绕过 96 KiB `max_response_bytes`，`/health` 新增 `read_image` 与 `extra_read_roots_count`）。
  - **重要实测说明**：经真机实测确认，Gemini Web Developer Mode 云端 MCP 桥当前会剥离工具返回的 `ImageContent` 图像块仅透传文本元数据，因此 `read_image` 保持 opt-in（适用于支持 MCP `ImageContent` 的客户端如 Claude Desktop / Cursor / Antigravity 及后续 Gemini 升级），**在 Gemini 网页端读图请使用 `gemlatch delegate --attach`**。
- **Gemini Web 线上稳定性关键修复（Nano Banana 3 冷启动 & 内联 v2 审批卡 & 断线恢复）**：
  - **内联审批卡片兼容**：适配 Gemini Web 将工具确认卡迁入 `message-content` 内联 `<remy-confirmation-card-v2>` 的前端变更，并过滤已禁用（`disabled` / `aria-disabled="true"`）的历史卡片，修复审批等待期间被误判完成并提前发送催促导致卡片取消的线上故障。
  - **冷启动与重页加载优化**：新对话优先复用空闲 `/app` 标签页并切前台防浏览器节流，允许 `readyState == "interactive"` 在输入框与门禁控件就绪后提前放行，新增 `GEMLATCH_READY_TIMEOUT_SEC`（默认 `60s`）并在发前失败时自动关闭泄漏标签页。
  - **审批/只读 Nonce 闭环与 CDP 重连加固**：引入 `src/delegate/monitor.rs` 与 `src/gemini_probe.js`，强化只读 `recon` / `review` nonce 定界提取、单次追问恢复、部分报告落盘以及 CDP 观测断线重连。
- **开源协议迁移与测试隔离**：
  - 自 `v0.5.1` 之后整体切换为 `GPL-3.0-only` 并新增 `NOTICE` 保留历史 MIT 归属声明；修复 `tests/core_tools.rs` 共享 `CARGO_TARGET_DIR` 竞争与 `tests/delegate_e2e.rs` 宿主 `GEMLATCH_*` 环境变量泄漏，全量测试增至 201 项。

## 0.5.1 (2026-12-05)

### ✨ 首跑闭环、一键接入主 Agent、Allow 实时提醒与社区 Linux `sh` 修复

- **一键接入主 Agent 自动外包（`gemlatch install-rule`）**：
  - 新增 `gemlatch install-rule --agent antigravity|claude|cursor --mention <AppName>`（支持 `--lang zh|en`、`--scope global|project`、`--ui-mode`、`--web-model`、`--output`、`--dry-run`、`--force`），自动探测本机 `examples/dispatch-delegate.{ps1,sh}` 真实绝对路径、填入应用名并默认附带 `-AutoSwitchWorkspace` / `--auto-switch-workspace`，彻底解决全局规则跨项目找不到脚本与越界报错问题。
  - Antigravity 自动写入 `~/.gemini/config/rules/gemlatch-delegation.md`（保留 `trigger: always_on` frontmatter）；Claude Code 使用幂等标记块安全更新 `~/.claude/CLAUDE.md` / 项目 `CLAUDE.md`（不破坏已有内容）；Cursor 写入 `.cursor/rules/gemlatch-delegation.mdc`。
  - 同步升级 `examples/delegation-rule.md` 与 `examples/delegation-rule.en.md`（移除过时 `v0.4` 标注、改用显式 `<GEMLATCH_DIR>` 绝对路径占位符、补齐单轮写任务书+派单范式与退出码 `10` 停手防烧额度红线）。
- **Allow / Deny 授权卡片实时提醒（100% 合规，绝不自动点击）**：
  - `delegate` Watchdog 首次检测到 Gemini Web 弹出 Allow / Deny 卡片时，立即在 `stderr` 输出响铃提示（`\x07`）并异步触发轻量系统桌面通知（Windows 托盘气泡 / macOS `osascript` / Linux `notify-send`），避免 Chrome 被 IDE 遮挡导致白等超时；设置 `GEMLATCH_NO_NOTIFY=1` 可关闭桌面通知，不影响 `stdout` JSON 格式。
- **`gemlatch doctor` 诊断增强与模块化拆分**：
  - 新增 **`tunnel`** 检查（回环探测 `127.0.0.1:4040/api/tunnels` 与 `.runtime/processes.json` 非敏感元数据，绝不读取密钥；未检测到时给出 `[WARN]` 不破坏退出码，`--skip-cdp` 下同样生效）与 **`gemini_language`** 检查（读取 `document.documentElement.lang`，非 `en*` 页面标 `[WARN]` 提示切换 English (US) 以显示 Developer Mode 入口）。
  - 将 `src/delegate/doctor.rs` 拆分为 `src/delegate/doctor/{mod.rs, checks.rs}` 提升可维护性，并更新 Windows CDP Hint 优先引导 `.\scripts\start-chrome.ps1`。
- **Windows 一键启动体验全面打磨**：
  - `scripts/start.ps1` 与 `scripts/rotate-key.ps1` 默认隧道由 `cloudflared` 切换为 `auto`（优先 `ngrok`，未安装自动回退 `cloudflared`），支持将显式 `-NgrokDomain` 自动保存至 `.runtime/ngrok-domain.txt` 供后续双击自动复用，并完善双路线隧道指引（30 秒免注册体验 `cloudflared` vs 长期稳用 `ngrok` 免费静态域名）。
  - 新增 `scripts/start-chrome.ps1`（自动定位 `chrome.exe` 并带独立 `--user-data-dir` 拉起 CDP 9222）与 `scripts/start-delegate.bat`（双击一键启动模式二网关，成功后自动检测并拉起调试版 Chrome 9222，并提醒首次 8→10 工具切换需在 Developer Mode 刷新）；`scripts/start.bat` 支持 `%*` 参数透传；同步加入 Windows Release ZIP 打包清单。
- **Linux / Unix `shell_exec` 默认 `sh` 兼容（感谢首位社区贡献者 [@Hilo114](https://github.com/Hilo114)，PR [#4](https://github.com/DicSeek/gemlatch/pull/4)）**：
  - 修复非 Windows 平台上 `Shell::default()` 与 `shell_exec` 默认尝试调用 `powershell` 的问题，统一对齐 `Shell::platform_default()`（Windows 默认 `powershell`，Linux/macOS 默认 `sh`），并按平台区分 `SERVER_INSTRUCTIONS` 与 `shell_exec` 工具 schema 描述。
- **文档与首跑排障完善**：
  - 中英文 `README` Quick Start 补齐第 6 步（`gemlatch install-rule` 自动接入）、`gemlatch doctor` 排障入口及醒目 `[!IMPORTANT]` 提示框（明确提醒新对话必须 `@<你的应用名>` 激活 MCP 工具、装规则后需新开主 Agent 对话）。
  - `docs/delegate-guide.md` 与 `docs/setup.md` 补齐真实 `gemlatch doctor` 输出样例、`install-rule` 参数表、模式一升模式二刷新提醒以及 Allow / Deny 授权窗口 3 招合规降弹窗 FAQ。

## 0.5.0 (2026-12-04)

### ✨ 开发者体验升级：`gemlatch doctor`、`-Tunnel ngrok` 与首跑防坑修复

- **新增一键诊断子命令 `gemlatch doctor`**：串联检查本地网关可达性（`GET /health` 新增 `version` 字段）、`enable_delegate` 开关、Chrome 136+ 独立 profile CDP 9222 连接、Gemini 标签页、登录态与输入框就绪状态（附当前 `ui_mode` / `web_model`）；支持 `--format text|json` 与 `--skip-cdp`（仅检查模式一网关），并对每一项失败给出具体可执行的修复 `Hint`。
- **Windows 一键脚本原生支持 `ngrok` 隧道**：`scripts/start.ps1` 新增 `-Tunnel cloudflared|ngrok|auto`（默认保持 `cloudflared` 向后兼容，`-Tunnel auto` 优先使用 `ngrok`）与可选 `-NgrokDomain`（及 `$env:GEMLATCH_NGROK_DOMAIN` 静态域名与注入校验），绕过系统代理轮询 `127.0.0.1:4040/api/tunnels` 获取公网 HTTPS 地址并检测 4040 端口冲突；`scripts/stop.ps1`、`scripts/rotate-key.ps1`（轮换密钥自动沿用上次隧道类型与域名）及 `scripts/verify-public.ps1` 同步支持双隧道并持久化 `Provider`/`Domain`。
- **修复新用户首跑必踩坑与文档对齐**：
  - `examples/dispatch-delegate.ps1` 与 `examples/dispatch-delegate.sh` 新增便携 Release 解压根目录 `../gemlatch(.exe)` 查找（位于 `PATH` 之后、`../target/release/gemlatch(.exe)` 之前），下载预编译包即可直接运行派单脚本。
  - 修正 `docs/delegate-guide.md` 中 Windows PowerShell 启动 Chrome 136 远程调试命令（自动定位 `chrome.exe` 常见安装路径、空值保护并正确展开 `$env:LOCALAPPDATA`）。
  - 对齐 `README.md`、`README.zh-CN.md` 与 `docs/setup.md` 中的密钥路径说明：明确手动 CLI `--key-file ./secret.key` 首次启动自动生成（Unix `0600` 权限），Windows `start.bat` / `scripts/start.ps1` 存放于 `.runtime/secret.key`。
- **测试补全**：新增 `gemlatch doctor` 单元测试与 `tests/delegate_e2e.rs` 全状态/双格式端到端测试。

## 0.4.2 (2026-12-04)

### ✨ 新建文件支持、安全加固、构建溯源与工程整理

- **默认安全模式支持新建文件（`safe_patch` `create: true`）**：`safe_patch` 新增显式 `create: true` 语义，支持在默认沙箱模式下安全创建新文件（自动补建父目录、严格校验沙箱与受保护路径），并完整纳入原子快照与 `rollback_last` 回滚链路。
- **安全边界与权限加固**：快照回滚保留原始文件权限；收紧 Python allowlist 与命令/shell 校验；补齐 MCP HTTP 请求体上限、鉴权恒定时间校验及 Windows junction/symlink 越界防护测试。
- **文本哨兵收紧与核心模块拆分**：`GEMLATCH_DONE:` 文本哨兵默认不采信，仅在显式开启 `--allow-text-sentinel`、`task_id` 匹配且未配置服务端 `--acceptance` 门时作为兜底；将 `src/delegate`、`src/tools`、`src/typescript`、`src/main` 机械拆分为模块化子目录，消除 clippy `too_many_arguments` 与 Linux 平台测试编译告警。
- **CI 矩阵、SLSA 构建溯源与文档重构**：CI 新增 `macos-latest` 与独立 `fmt & clippy` 任务；GitHub Release 新增 `actions/attest-build-provenance@v2` 构建溯源证明；精简中英文 `README` 并拆分 `docs/setup.md`、`docs/reference.md`、`docs/internal/cdp-findings.md` 与 `examples/README.md`，同步补齐 Chrome 136+ 独立 `--user-data-dir` 说明。

## 0.4.1 (2026-12-03)

### 🐛 关键缺陷修复与跨平台加固

- **Antigravity / Cursor 规则模板修复**：为 `examples/delegation-rule.md` 与 `examples/delegation-rule.en.md` 补齐 Antigravity 必需的 `trigger: always_on` YAML frontmatter（修复复制到 `~/.gemini/config/rules/` 被静默丢弃的问题），补充 Cursor `.mdc` 说明，将不存在的 `acceptance_results` 字段更正为 `acceptance_summary` / `acceptance_history`，并移除示例中硬编码的内部模型名 `Hydrogen`。
- **PowerShell 5.1 崩溃与派单脚本修复**：`examples/dispatch-delegate.ps1` 改用 UTF-8 `System.Diagnostics.Process` 捕获子进程输出（修复 PS 5.1 下 `$ErrorActionPreference = 'Stop'` + `2>` 遇任意 stderr 即抛 `NativeCommandError` 崩溃的问题），为 `Invoke-WebRequest` fallback 补加 `-Proxy $null`；`dispatch-delegate.ps1` 与 `dispatch-delegate.sh` 移除默认强锁 `Hydrogen`（改为按 CLI 默认不强制），并在 `--batch-file` / `-BatchFile` 模式下补齐工作区自动热切（`workspace set`）。
- **Rust 运行时、验收门与交叉审查修复**：
  - `src/exec.rs`：`AllowlistExecutor` 剥离 Windows `\\?\` verbatim 工作目录前缀，并改为复用 `process::run_with_capture` 进程树监管（Windows Job Object / Unix 进程组），避免超时或 `/abort` 残留孙进程。
  - `src/tools.rs`：`report_task_done` 的 `ExecutionGuard` 总超时上限随验收命令数放大至最高 `3600s`；修复 `--unrestricted-fs` 下 `code_search` 对工作区外路径/单文件传相对 `glob` 失效的问题。
  - `src/gemini_dom.rs`：`--web-model` 菜单匹配改用 Unicode 分词（`/[^\p{L}\p{N}]+/u`）与两轮精确优先匹配；`parse_sentinel` 跳过围栏代码块并补充 `risk_points` 透传。
  - `src/delegate.rs`：`parse_review_findings` 支持剥离 Markdown 修饰（如 `**VERDICT: APPROVE**`）、屏蔽否定语境误判，且仅统计行首 `[BLOCKER]`/`[WARNING]` 标签（修复 `"No [BLOCKER] or [WARNING] issues found."` 被误判为退出码 `14` 的缺陷）。
  - `src/main.rs`：本地控制面 `local_headers` 补拦 `via`、`x-forwarded-host`、`true-client-ip`。
- **运维脚本、行尾与文档同步**：`scripts/stop.ps1` 补齐便携版根目录 `gemlatch.exe` 匹配；`scripts/start.bat` 安全剥离尾随反斜杠；`examples/allowlist.node.toml` 补充 Windows `node` 入口示例；`.gitattributes` 补齐 `*.sh text eol=lf`；同步修正 `README.md`、`README.zh-CN.md`、`docs/delegate-guide.md` 与 `docs/cdp-findings.md` 的退出码、字节上限、参数名与临时 allowlist 路径；精简三平台 Release 归档体积并新增 README 演示 GIF。

## 0.4.0 (2026-12-02)

### ✨ 核心新增：服务端验收门、交叉审查、批量队列与精细退出码

- **任务书模板（`--template recon|build|test|review`）**：由服务端在 `get_pending_task` 中自动注入标准化工具约束与汇报规范。
- **服务端验收门（`--acceptance` / `--acceptance-note` / `--acceptance-cwd` / `--acceptance-timeout-sec` / `--max-acceptance-retries`）**：`report_task_done` 触发服务端真实执行验收命令（支持 `preset:<name>`），未通过则自动打回 Web 端修错直至通过或耗尽重试上限。
- **两层紧凑汇报（`--max-stdout-bytes` 默认 `3072` + `--report-path`）**：stdout 严格控制在 `<= 3 KiB` 内进一步节省主代理上下文，完整报告自动落盘 `.mcp-trash/reports/<task_id>.json` 按需读取。
- **第二会话独立交叉审查（`--cross-review` / `--review-model` / `--review-timeout-sec` / `--fail-on-review-blocker`）**：任务完成后另开独立只读会话审查 `git diff`，发现 `BLOCKER` 或 `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker` 时返回退出码 `14`。
- **批量顺序队列（`gemlatch delegate-batch --batch-file`）**：顺序执行 JSON 清单中的多个独立子任务，支持 `--stop-on-error` 与优先级退出码聚合。
- **候选模型回退与精细退出码**：`--web-model` 支持逗号分隔或重复传参的候选列表（如 `"Hydrogen,Pro"`）；细化标准退出码体系（`0–7`、`10–14`），并同步更新 Windows/Linux/macOS 派单脚本与规则模板。
- **文档、多语言预设与合规说明**：`README.md` 升级为英文主文档并配套 `README.zh-CN.md`（同步更新三平台 Release 打包清单），新增主代理额度对比配图、`examples/allowlist.{python,node,go}.toml` 多语言白名单预设，以及 100% 官方原生 MCP 合规与账号安全专章。

## 0.3.0 (2026-12-02)

### ✨ 核心新增：`delegate` 闭环 + 本地任务总线 + 纯 Rust CDP

- **本地任务总线与控制面（`src/task_bus.rs`）**：支持 10 状态任务生命周期、`.mcp-trash/tasks.json` 原子持久化与 symlink/损坏 fail-closed、`tokio::sync::watch` 秒级唤醒及 `McpHeartbeat` 实时工具追踪；受 `local_only` 中间件与 `--enable-delegate` 双重门禁保护的 `/local/tasks*`（含 `/wait`、`/cancel`、`/finalize`）及扩展 `/health`。
- **2 个显式开启的委派 MCP 工具**：仅在 `--enable-delegate` 或 `allowlist.toml` 中 `enable_delegate = true` 时暴露 `get_pending_task`（纯只读）与 `report_task_done`（`readOnlyHint=false, destructiveHint=false, idempotentHint=true`），默认模式严格保持 8/9 工具零回归。
- **纯 Rust 无 TLS 回环 CDP 客户端与 DOM 适配层（`src/local_http.rs`、`src/cdp.rs`、`src/gemini_dom.rs`）**：严格 URI authority 校验拒绝非回环与 userinfo 绕过；中英文双语选择器与 Allow/Deny 识别、防对话正文误报 Captcha/限流、支持外部 `--selectors <toml>` 覆盖与 `GEMLATCH_DONE:` 哨兵兜底。
- **`gemlatch delegate` 与 `gemlatch task` 子命令（`src/delegate.rs`）**：单命令阻塞式委派、独立新标签页（`--new-chat`）与会话精准续接（`--continue`）、防空转双信号 Watchdog、所有退出路径终态闭环回写（零幽灵任务）、合法 `<= 16 KiB` JSON/Markdown 报告与 `0/1/2/3/4/5` 标准退出码。
- **`--ui-mode` / `--web-model` 硬性门禁与模型/模式观测**：支持 CLI 参数与 `GEMLATCH_UI_MODE` / `GEMLATCH_WEB_MODEL` 环境变量；按 `ensure_ui_mode` → `ensure_web_model` → 发前 `probe_page` 复核执行 fail-closed 校验（未达标即取消任务并退出码 `1`）；`selectors.toml` 新增 `mode_button`、`model_picker`、`model_option` 覆写字段；`probe-cdp` 与委派报告同步输出 `ui_mode` / `web_model`。
- **`--version` / `-V` 与最终会话 URL 自动回写**：`gemlatch --version` / `-V` 输出当前版本号；Watchdog 检测到新对话由 `/app` 跳转到 `/app/<id>`（或 `/u/<n>/app/<id>`）时自动去重回写 `delegate-session.json` 并同步到最终报告（绝不退化覆盖）。
- **本机回环零重启热切工作区（`GET/POST /local/workspace`、`gemlatch workspace`、`delegate --workspace`）**：新增受 `local_only` 中间件保护（经公网隧道一律 `403`）的工作区热切控制面，支持在无活跃任务与飞行中工具调用时（忙碌返回 `409 Conflict`）毫秒级切换工作区而无需重启网关或重连隧道；支持 `gemlatch workspace get/set` 与 `gemlatch delegate --workspace <dir>` 自动切换。
- **可选自由文件系统模式（`--unrestricted-fs` / `allow_unrestricted_fs = true`）**：默认保持严格 `--root` 安全沙箱不变；显式开启后 8 个原生工具与 `shell_exec` 支持任意绝对路径与跨目录访问（含跨目录 `safe_patch` 原子快照与 `rollback_last` 回滚、跨目录 `git_diff`），同时通过 `SandboxPath` 受保护路径黑名单始终禁止模型读取、搜索或修改 `allowlist.toml` 与 `secret.key`；`/health` 新增 `fs_mode` 与 `unrestricted_fs` 字段。
- **开箱即用 `examples/` 模板与 Release 发行包补全**：`examples/` 新增省额 5 法则中英文 Delegation Rule 模板与支持 `-AutoSwitchWorkspace` / `--auto-switch-workspace` 及自由模式感知的 Windows/macOS/Linux 单回合派单脚本；三平台 Release 压缩包统一打包完整 `docs/` 与全部 `examples/` 文件。

## 0.2.0 (2026-12-01)

### ✨ 核心新增与增强

- **96 KiB 只读输出与精确续读**：批量文件读取和代码搜索的默认响应上限由 32 KiB 提升至 **96 KiB**（可通过 `max_response_bytes` 配置）；触发截断时保留完整行，并在末尾输出结构化续读清单（文件、已读行号及剩余起止行号）。
- **按文件查看完整 `git_diff`**：新增只读 Git Diff 能力，支持按工作区相对路径过滤、暂存区（`staged`）、指定 `base_ref` 对比及自定义上下文行数；内置路径防穿越校验与外部 Git 环境变量隔离，超长时标明截断位置。
- **TypeScript / TSX 符号大纲**：代码大纲在 Rust（`.rs`）之外新增 `.ts` / `.tsx` 支持，可提取带 1-based 行号的顶层类型、函数、类方法及导出组件签名，自动跳过 `.d.ts`、`dist` 和 `node_modules`。
- **可选自由 Shell（`shell_exec`）**：支持在工作区或子目录执行 PowerShell / CMD 命令，内置 Windows UTF-8 编码处理、超时/取消时整棵进程树清理（Windows Job Object / Unix 进程组），以及超长输出的头尾保留截断（保留首部与末尾报错摘要）。

### 🔐 安全与工程改进

- **Safe-by-Default 单仓双模式**：`shell_exec` **默认关闭**——默认启动仅暴露 8 个受控工具，直接调用 `shell_exec` 会返回 `-32601 (METHOD_NOT_FOUND)` 并在执行层拦截；仅当配置 `allow_shell_exec = true` 或传入 `--enable-shell-exec` 时开启完整 9 工具模式。`/health` 同步返回 `tools` 数量与 `shell_exec` 状态。
- **去硬编码与依赖清理**：`--key-file` 改为可选参数（缺省解析为可执行文件同目录下的 `secret.key`）；清理未使用依赖并完善 `.gitignore`（新增 `*.key`、`.claude/`、`HANDOFF.md` 等）。
- **测试补齐**：新增双模式隔离、进程树超时/取消回收、96 KiB 续读、单文件/暂存区 `git_diff` 及 TS/TSX 大纲回归测试，`fmt / clippy / test` 全部通过。
