# GemLatch v0.7.1

## 简体中文

**GemLatch v0.7.1 是一个聚焦稳定性与体验的修复版本。** 它解决了四个由社区反馈的实际问题：`get_pending_task` 每次调用都弹出授权卡、长对话在 `--continue` 下超过约十轮后只读任务永久超时、隐藏窗口下读不到最新回复，以及 `@mention` 失败后残留草稿污染下一次会话。同时新增 `gemlatch install-rule --mode skill`，让委派规则按需触发而非常驻加载。

### 🐛 修复

- **`get_pending_task` 不再触发授权卡（#34）**
  - 在 v0.6.8 中，`get_pending_task` 被标注为 `readOnlyHint: false`，Gemini Web 因此在每次调用前弹出确认卡。`gemlatch delegate` 一旦发现确认卡就以退出码 `4` 结束，导致任何委派都无法启动，手动选择 "Always allow" 也不会延续到下一个会话。
  - 现在 `get_pending_task` 声明 `idempotentHint: true`。首次调用仍会认领任务，但重复调用返回同一个活跃任务，对客户端而言是幂等的，因此 Gemini 不再弹卡。
- **长对话 `--continue` 不再在约十轮后超时（#36）**
  - Gemini Web 的 `infinite-scroller` 虚拟滚动会把渲染中的 `message-content` 数量封顶在 `10` 条：底部新增一条回复时，顶部会卸载一条旧回复。派单前后的 `reply_count` 都是 `10`，`10 > 10` 恒为假，只读的 `recon` / `review` 任务因此永远等不到新回复，直到 `--timeout-sec` 耗尽并以退出码 `5` 结束。
  - 新回复的判定现在同时参考条数、最新回复的指纹与长度。虚拟滚动导致条数不变时，指纹或长度的变化同样被视为新回复。
- **隐藏或最小化窗口下也能读到最新回复（#36）**
  - 当 Chrome 窗口被最小化或隐藏时，最新的 `div.markdown.animate` 可能停在 `height: 0`。此时 `textContent` 已经包含完整结果，但 `innerText` 为空，节点也会被可见性过滤排除。
  - 探测逻辑在可见节点为空时回退到零尺寸节点并读取 `textContent`，只读 nonce 任务在后台窗口中也能正常结案。
- **`@mention` 失败后不再残留草稿（#35）**
  - Gemini Web 会把未发送的输入保存为草稿并在新对话中恢复。一次失败的中止尝试会把 `@AppName` 留在输入框里，被带到下一次委派，并再次导致发送前校验失败。
  - 现在每次派发前都会清空输入框，无论是否带 `@mention`。

### ✨ 新增

- **批处理调度器后台化与状态令牌**
  - `batch_submit` 现在启动独立的后台调度器进程，CLI 返回后批次继续运行，每个批次保留独立的 `stderr` 日志便于排查。
  - `batch_wait` 使用 `batch-state` 令牌，只在批次状态真正变化时返回，避免无意义的轮询唤醒。
- **批处理编排工具仅限已验证的本地请求**
  - `batch_submit`、`batch_status`、`batch_wait` 与 `batch_cancel` 只对通过本地校验的请求开放。
  - 请求一旦携带代理、隧道或浏览器来源的转发头（如 `x-forwarded-for`、`cf-connecting-ip`、`origin`）即被拒绝，公网 `/mcp/<key>` 端点因此无法编排宿主机批次。
- **任务与批次指标**
  - 报告新增 `metrics` 字段，记录排队等待、CDP 派发等待、生成耗时、MCP 工具调用次数与累计耗时、验收耗时及总时长，便于衡量蜂群并发与额度使用效率。
- **`gemlatch install-rule --mode skill`（#30）**
  - 默认行为保持不变：`--mode always-on` 写入常驻生效的全局或项目规则。
  - `--mode skill` 改为写入按需触发的 `SKILL.md`：Claude Code 使用 `~/.claude/skills/gemlatch-delegation/SKILL.md`，Antigravity 使用 `~/.gemini/config/skills/gemlatch-delegation/SKILL.md`，项目级使用 `.agents/skills/` 或 `.claude/skills/`，Cursor 使用 `.cursor/skills/`。
  - 生成的 `description` 明确声明仅在用户显式要求使用 GemLatch 或委派给 Gemini Web 时才触发。日常对话不加载这段规则，不占用上下文，也不会在网关未启动时误触发委派。

### ⚠️ 升级说明

1. **刷新一次 Custom MCP App**：工具注解发生变化，建议在 Gemini Web **Developer Mode** 中刷新并重新保存一次 Custom App，使工具 schema 与网关保持一致。
2. **安装方式不变**：从下方 Assets 下载对应平台的压缩包，校验 `SHA256SUMS` 后解压使用。
3. 完整文档：[delegate-guide.md](https://github.com/DicSeek/gemlatch/blob/v0.7.1/docs/delegate-guide.md) 与 [reference.md](https://github.com/DicSeek/gemlatch/blob/v0.7.1/docs/reference.md)。

## English

**GemLatch v0.7.1 is a stability and usability release.** It fixes four issues reported by the community: a confirmation card on every `get_pending_task` call, permanent timeouts for read-only tasks in long `--continue` chats, missing replies in hidden windows, and leftover drafts after a failed `@mention`. It also adds `gemlatch install-rule --mode skill` so the delegation rule can be loaded on demand instead of in every conversation.

### 🐛 Fixes

- **`get_pending_task` no longer triggers a confirmation card (#34)**
  - v0.6.8 advertised `get_pending_task` with `readOnlyHint: false`, so Gemini Web showed a confirmation card before every call. `gemlatch delegate` exits with code `4` as soon as it sees a card, which prevented any delegation from starting, and choosing "Always allow" did not carry over to the next chat.
  - `get_pending_task` now advertises `idempotentHint: true`. The first call still claims the task, but repeated calls return the same active task, which is idempotent from the client's perspective, so Gemini no longer shows the card.
- **Long `--continue` chats no longer time out after about ten turns (#36)**
  - Gemini Web's `infinite-scroller` caps the rendered `message-content` nodes at `10`. Adding a new reply unloads the oldest one, so `reply_count` stays at `10` before and after dispatch. `10 > 10` was always false, and read-only `recon` / `review` tasks waited until `--timeout-sec` expired with exit code `5`.
  - New replies are now detected from the reply count together with the latest reply's fingerprint and length, so a flat count no longer hides a new reply.
- **Latest replies are readable in minimized or hidden windows (#36)**
  - When the Chrome window is minimized or hidden, the newest `div.markdown.animate` can stay at `height: 0`. Its `textContent` already holds the finished reply while `innerText` is empty, and the node is filtered out by the visibility check.
  - When no visible reply is found, the probe now falls back to zero-size nodes and reads `textContent`, so read-only nonce tasks settle in background windows.
- **A failed `@mention` no longer leaves a draft behind (#35)**
  - Gemini Web restores unsent input as a draft in new chats. An aborted attempt left `@AppName` in the input box, which was carried into the next delegation and made the pre-send app check fail again.
  - The input box is now cleared before every dispatch, with or without an `@mention`.

### ✨ Added

- **Detached batch scheduler and state tokens**
  - `batch_submit` now launches a detached background scheduler, so a batch keeps running after the CLI returns, and each batch keeps its own `stderr` log for troubleshooting.
  - `batch_wait` uses a `batch-state` token and returns only when the batch state actually changes, which avoids needless polling wake-ups.
- **Batch orchestration tools are local-only**
  - `batch_submit`, `batch_status`, `batch_wait`, and `batch_cancel` are served only to requests verified as local.
  - A request carrying proxy, tunnel, or browser-origin forwarding headers such as `x-forwarded-for`, `cf-connecting-ip`, or `origin` is rejected, so a public `/mcp/<key>` endpoint cannot orchestrate host batches.
- **Task and batch metrics**
  - Reports now include a `metrics` field with queue wait, CDP dispatch wait, generation time, MCP tool call count and cumulative time, acceptance time, and total duration, which makes it easier to measure swarm concurrency and quota efficiency.
- **`gemlatch install-rule --mode skill` (#30)**
  - The default is unchanged: `--mode always-on` writes an always-on global or project rule.
  - `--mode skill` writes an on-demand `SKILL.md` instead: `~/.claude/skills/gemlatch-delegation/SKILL.md` for Claude Code, `~/.gemini/config/skills/gemlatch-delegation/SKILL.md` for Antigravity, `.agents/skills/` or `.claude/skills/` for project scope, and `.cursor/skills/` for Cursor.
  - The generated `description` states that the skill is used only when the user explicitly asks for GemLatch or delegation to Gemini Web. Ordinary chats do not load the rule, spend no context on it, and cannot trigger delegation while the gateway is offline.

### ⚠️ Upgrade Notes

1. **Refresh your Custom MCP App once**: tool annotations changed, so refresh and re-save your Custom App in Gemini Web **Developer Mode** to keep its tool schema in sync.
2. **Installation is unchanged**: download the archive for your platform from the assets below, verify it against `SHA256SUMS`, and extract it.
3. Full documentation: [delegate-guide.md](https://github.com/DicSeek/gemlatch/blob/v0.7.1/docs/delegate-guide.md) and [reference.md](https://github.com/DicSeek/gemlatch/blob/v0.7.1/docs/reference.md).
