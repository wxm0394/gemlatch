# GemLatch v0.7.0

## 简体中文

**GemLatch v0.7.0 正式发布：全面进入「蜂群模式（Swarm Mode）」时代！**

此前，单任务委派已经能让 Claude Code / Cursor / Antigravity 在等待期间以 `0` Token 把重活外包给 Gemini 网页端；而在 **v0.7.0** 中，GemLatch 彻底突破了单任务串行天花板——无需多条隧道、无需多账号、无需破坏现有工作区，**仅凭单个本地二进制和同一条 `/mcp/<key>` 端点，即可把你的 Gemini 网页端瞬间扩展为最高 8 路并发的本地 Agent 蜂群**！

### 🐝 核心王牌：蜂群模式（Swarm Mode，最高 8 路并发）

- **两种并发范式，按场景自由切换**：
  1. **单任务独立并发 + 增量唤醒（`gemlatch delegate --concurrent`）**：主 Agent（如 Antigravity）可以在同一轮直接并行拉起多条独立后台委派。**不再被“木桶效应”拖慢——任意一个子任务跑完就立刻返回结果、唤醒主 Agent 推进下一步，其余任务继续在后台并行奔跑**，全程等待 `0` Token 消耗！
  2. **声明式 DAG 批量蜂群编排（`gemlatch delegate-batch --max-parallel 1..=8`）**：通过 Manifest v2 一份清单同时编排多模块侦察、并行实现与独立交叉审查，原生支持 `depends_on` DAG 依赖图（前驱一完即刻触发后继）、`exclusive_group` 互斥串行、`access: "read_only" | "write"` 读写隔离以及 `allow_write` 路径重叠预检。
- **单一公网端点，严格按 `task_id` 零串线隔离**：
  - 彻底适配 Gemini Web Custom MCP App 单静态 URL 与单 `@mention` 的真实限制：全量 MCP 工具 schema 新增可选 `task_id` 参数；一旦进入并发模式，网关强制按 `task_id` 将每一次工具调用、心跳、写围栏、验收与取消精准绑定到各自专属的 `AgentTools` 实例，缺失或不匹配一律 fail-closed 拒执行，绝不串线。
- **同基线独立 Worktree + 越界写围栏硬锁**：
  - 并发写任务强制 `--isolate`，批处理自动在派发前锁定同一共享 `base_head` SHA，各 worker 在仓库外独立 `git worktree` 中并行改码、独立验收、各自产出可审阅的提交或补丁；即使网关处于 `--unrestricted-fs` 模式，隔离工作树仍强制开启写根围栏，绝不污染原仓库或其他 worker。只读任务则强制禁用写工具与 shell 执行。
- **跨进程 CDP 标签页原子租约 + 前台派发互斥锁**：
  - 独家设计跨进程 OS 文件锁与目标页租约机制（`cdp_lease`）：自动复用空闲 `/app` 页或通过 CDP `/json/new` 自动开启独立 Gemini 标签页；**仅对切模式 / 选模型 / `@mention` / 发消息这几秒的关键 UI 交互做串行加锁与错峰（默认 2 秒），发出瞬间立刻释放前台焦点——随后全部标签页真正同时并行推理、同时并行调取本地 MCP 工具！** 会话文件按任务隔离至 `.mcp-trash/delegate-sessions/<task_id>.json`。
- **生产级断点持久化、可控续跑与防重放保护**：
  - 批次状态实时持久化至 `.runtime/<port>/batches/<batch_id>.json`（≥64 KiB 清单自动外置 `<sha256>.manifest` 并校验哈希），配套新增 `gemlatch delegate-batch --resume <batch-id>`、`gemlatch task batch-status [<batch-id>] [--summary]`、`gemlatch task batch-cancel <batch-id> [--abort-inflight]`。
  - 遇到限流（退出码 `15`）、CAPTCHA、登录拦截或 Allow/Deny 确认卡（退出码 `4`）时，**第一时间全局暂停新派发并完整保全已完成结果**；发送阶段若遇网络/CDP 异常则标记 `send_state_unknown` 永不盲目重发。
- **结合按需模型路由，把并发和额度用出性价比**：
  - 配合 v0.6.7 的 `--task-reasoning everyday`（`Hydrogen`）与 `--task-reasoning deep`（`Neon`），推荐 **4–6 路 Hydrogen 并行做代码侦察/文档分析**、**2–4 路隔离写任务并行实现**、**2–3 路 Neon 专攻架构与深度安全审查**，做到速度与质量兼得。

### 🛡️ 其他重要升级与加固

- **Gemini Web `@mention` v2 与前端 DOM 适配加固**：拆分提示准备与提交链路，强化新版 `@` 提及菜单识别、chip 校验、输入光标处理与脱敏诊断；`selectors.toml` 新增 `mention_chip` / `mention_option` 覆盖项，配套新增离线回归测试 `tests/gemini_mention_fixtures.js`。
- **Windows Edge 自动回退与英文入口**：`scripts/start-chrome.ps1` 默认打开 `https://gemini.google.com/app?hl=en`；当本机未安装 Chrome 时自动回退到 Microsoft Edge（`msedge.exe`）并隔离使用 `gemlatch-edge-profile`，`gemlatch doctor` 诊断提示同步适配。
- **派单辅助脚本全面同步**：`examples/dispatch-delegate.ps1` 与 `examples/dispatch-delegate.sh` 全面支持 `-Concurrent` / `--concurrent`、`-MaxParallel` / `--max-parallel`（`1..=8`）、`-Resume` / `--resume`、隔离选项与 `-TaskReasoning`，默认不再硬编码覆盖模型名称。

### ⚠️ 升级必读与合规声明

1. **老用户启用蜂群前必做一步**：由于全量 MCP 工具 schema 新增了可选 `task_id` 参数，升级到 v0.7.0 后，请先回 Gemini Web **Developer Mode 刷新并重新保存一次你的 Custom MCP App**，再启用 `--concurrent` 或 `--max-parallel > 1`。
2. **平台并发风险声明**：`1..=8`（默认仍为 `1`）是 GemLatch 本地的工程保护上限，Google 并未承诺或保证任何特定的多标签页并发安全值；如触发限流或人机校验，GemLatch 会立即暂停新任务并交由你在浏览器中手动处理，绝不绕过平台限制。
3. 完整用法与 Manifest v2 字段说明见[委派指南](https://github.com/DicSeek/gemlatch/blob/v0.7.0/docs/delegate-guide.md)与[架构参考](https://github.com/DicSeek/gemlatch/blob/v0.7.0/docs/reference.md)。

---

## English

**GemLatch v0.7.0 introduces Swarm Mode — turning your single local GemLatch gateway and personal Gemini Web session into up to 8 concurrent subagents while keeping host waiting cost at `0` tokens.**

### 🐝 Headline Feature: Swarm Mode (Up to 8 Concurrent Workers)

- **Two complementary concurrency workflows**:
  1. **Standalone incremental concurrency (`gemlatch delegate --concurrent`)**: Host agents (Antigravity, Claude Code, Cursor) can launch multiple independent background delegations in parallel and **react immediately as soon as any single task completes while the remaining tasks keep running** — eliminating the slowest-task bottleneck without polling.
  2. **Declarative DAG batch swarm (`gemlatch delegate-batch --max-parallel 1..=8`)**: Manifest v2 orchestrates multi-module recon, parallel isolated edits, and independent cross-reviews with `depends_on` DAG scheduling, `exclusive_group` serialization, `access: "read_only" | "write"` separation, and overlapping `allow_write` preflight checks.
- **Single `/mcp/<key>` endpoint with strict fail-closed `task_id` routing**:
  - Designed for Gemini Web's single static Custom MCP App URL constraint: every MCP tool schema now accepts an optional `task_id` (enforced in concurrent mode), routing each tool call, heartbeat, write fence, acceptance run, and cancellation exclusively to its bound `AgentTools` context — zero cross-task bleed.
- **Pinned-base isolated worktrees & enforced write-root containment**:
  - Concurrent write tasks require `--isolate` (batch swarms pin one shared `base_head` SHA upfront) and run in clean external `git worktree` checkouts with strict write-root containment even under `--unrestricted-fs`. Read-only workers strip mutating and shell tools automatically.
- **Cross-process CDP tab leasing & serialized UI dispatch lock (`cdp_lease`)**:
  - Automatically leases idle `/app` tabs or opens fresh Gemini tabs via CDP `/json/new` under atomic cross-process file locks. Only the brief foreground setup (UI mode, model gate, `@mention`, prompt send + configurable `GEMLATCH_SWARM_STAGGER_MS`, default `2000ms`) is serialized; once sent, all tabs generate and invoke local MCP tools in true parallel. Sessions persist per task under `.mcp-trash/delegate-sessions/<task_id>.json`.
- **Durable checkpoints, controlled `--resume`, and non-replay safety**:
  - Batch checkpoints persist in `.runtime/<port>/batches/<batch_id>.json` (manifests >=64 KiB spill to hash-verified `<sha256>.manifest` files), paired with `gemlatch delegate-batch --resume <batch-id>`, `gemlatch task batch-status [<batch-id>] [--summary]`, and `gemlatch task batch-cancel <batch-id> [--abort-inflight]`.
  - Any rate limit (`15`), CAPTCHA, sign-in redirect, or Allow/Deny card (`4`) immediately pauses new dispatches while preserving completed outputs; uncertain sends record `send_state_unknown` and never auto-replay.
- **Smart concurrency + Task reasoning pairing**:
  - Combine Swarm Mode with `--task-reasoning everyday` (`Hydrogen`) and `--task-reasoning deep` (`Neon`): recommended `4–6` Hydrogen workers for read-only recon/doc scans, `2–4` workers for isolated writes, and `2–3` Neon workers for deep architecture or security reviews.

### 🛡️ Additional Improvements

- **Gemini Web `@mention` v2 hardening**: split prompt preparation/submission, hardened mention option & chip detection, caret handling, sanitized diagnostics, `mention_chip` / `mention_option` overrides in `selectors.toml`, and offline regression tests (`tests/gemini_mention_fixtures.js`).
- **Windows Edge fallback & English entry URL**: `scripts/start-chrome.ps1` opens `https://gemini.google.com/app?hl=en` and automatically falls back to Microsoft Edge (`msedge.exe`) with a dedicated `gemlatch-edge-profile` when Chrome is not installed; `gemlatch doctor` hints updated accordingly.
- **Updated dispatch helpers**: `examples/dispatch-delegate.ps1` and `examples/dispatch-delegate.sh` support `--concurrent`, `--max-parallel 1..=8`, `--resume`, isolation flags, and `--task-reasoning` without forcing a default web model override.

### ⚠️ Upgrade Notes & Concurrency Notice

1. **Refresh your Custom MCP App once**: Because all MCP tool schemas now include optional `task_id`, existing users must refresh and re-save their Custom App in Gemini Web **Developer Mode** before using `--concurrent` or `--max-parallel > 1`.
2. **Platform risk notice**: `1..=8` (default `1`) is GemLatch's local engineering cap. Google does not guarantee or permit any specific multi-tab concurrency limit; rate limits (`15`) and human gates (`4`) immediately pause new dispatches for manual handling in your browser.
3. Full documentation: [delegate-guide.md](https://github.com/DicSeek/gemlatch/blob/v0.7.0/docs/delegate-guide.md) and [reference.md](https://github.com/DicSeek/gemlatch/blob/v0.7.0/docs/reference.md).
