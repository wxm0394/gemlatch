**简体中文** | [English](README.md)

# GemLatch

[![CI](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml/badge.svg)](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/DicSeek/gemlatch?sort=semver)](https://github.com/DicSeek/gemlatch/releases/latest)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

让 Claude Code、Cursor 或 Antigravity（反重力）把重活派给**最高 8 路并发的 Gemini 网页端蜂群子代理（Swarm Mode）**，主代理等待期 `0` Token 等结果——或通过官方 MCP Developer Mode 直接把 Gemini 网页端变成你的本地 Coding Agent。

<p align="center">
  <img src="docs/images/demo-2-subagent-split.gif" alt="GemLatch 子代理闭环委派演示" width="820">
</p>
<p align="center">
  <img src="docs/images/quota-comparison-zh.png" alt="GemLatch 主代理额度对比与双模式架构" width="820">
</p>

## 适用前提

GemLatch 依赖 Google 官方的 Custom MCP Apps / Gemini Apps Developer Mode（[gemini.google.com/devmode](https://gemini.google.com/devmode)）。**最主要的条件是使用 English 界面**：先将 Google 账号语言设为 **English (United States)**，重新加载 Gemini 网页端，再查找 Developer Mode 入口。

同时检查账号设置：

1. **使用个人 Google 账号**（暂不支持 Google Workspace 企业 / 教育账号）。
2. **开启 Gemini Apps Activity / History**（历史记录）。

此外，Google 仅接受**公网 HTTPS 的 Streamable HTTP 端点**（MCP `2025-03-26`–`2025-11-25`），不支持 `localhost` 直连或旧版 SSE，需配合 HTTPS 隧道（推荐 `ngrok`，亦支持 `cloudflared`）。可选 `delegate` 模式还要求 Chrome 以 `--remote-debugging-port=9222` 配合独立 `--user-data-dir` 启动（Chrome 136 起强制要求）。

（可用性参考：美国 US 地区、年满 18 岁等因素可能影响入口开放；请以实际账号是否显示 Developer Mode 入口为准，仅切换语言不保证获得访问权限。）

## 安装

前往 [GitHub Releases](https://github.com/DicSeek/gemlatch/releases/latest) 下载对应平台压缩包，解压后直接运行：

```bash
# Linux / macOS — 首次运行自动生成 ./secret.key（0600 权限）；Windows 解压后可直接双击 start.bat
./gemlatch --root /path/to/your/project --allowlist ./allowlist.toml --key-file ./secret.key
```

Windows 一键 PowerShell 脚本（`start.ps1` / `stop.ps1` / `rotate-key.ps1`）、源码编译（`Rust 1.96+`）及隧道配置详见 [docs/setup.md](docs/setup.md)。

## 快速开始

1. **通过 HTTPS 暴露本地网关**：启动 `gemlatch`（默认端口 `3006`）并运行 `ngrok http 127.0.0.1:3006`（或 `cloudflared tunnel --url http://127.0.0.1:3006`），将域名与首次启动自动生成的 43 位密钥（手动运行位于 `./secret.key`，Windows `start.bat` / `scripts/start.ps1` 位于 `.runtime/secret.key`）拼为 `https://<你的域名>/mcp/<key>`。
2. **打开 Gemini 网页端 Developer Mode**：将 Google 账号语言设为 English (US)，打开 [gemini.google.com](https://gemini.google.com)，在左侧边栏 **Preferences** 下进入 `</> Developer Mode`。
3. **添加 Custom MCP App**：填入完整 `https://.../mcp/<key>`、协议选 `Streamable HTTP` 并保存——默认应识别到 **8 个工具**（加 `--enable-shell-exec` 为 `9` 个，加 `--enable-delegate` 为 `10` 个，再加 `--enable-read-image` 最高 `12` 个）。
4. **跑通首个本地 Coding Agent 任务**：新开对话输入一次 `@<你的应用名>` 激活（同一会话后续无需重复 `@`），让 Gemini 调用 `workspace_snapshot` 或 `code_outline` 分析代码；写操作会自动弹原生 **Allow / Deny** 确认卡片。
5. **跑通首个子代理任务（可选）**：加 `--enable-delegate` 启动网关，以 `--remote-debugging-port=9222 --user-data-dir=<独立目录>` 启动已登录 Gemini 的 Chrome，运行 `gemlatch delegate --task-file task.md --mention <应用名> --new-chat --format json`。
6. **接入主 Agent 自动外包**：运行 `gemlatch install-rule --agent antigravity --mention <应用名>`（同样支持 `claude` / `cursor`，自动写入对应规则位置并填入绝对路径与 App 名），随后在主 Agent 中**新开一个对话**即可自动生效。Windows 可直接双击 `start-delegate.bat` 同时启动模式二网关并自动拉起调试版 Chrome（首次从 8 工具切到 10 工具需在 Developer Mode 刷新保存一次）。

> [!IMPORTANT]
> - **在 Gemini 网页端必须 `@<你的应用名>` 才会调用 MCP 工具**：每次在 Gemini 网页端**新开对话**时，首条消息务必输入 `@<你的应用名>`（你在 Developer Mode 里填的 Custom MCP App 名称）激活工具，否则 Gemini 不会调用本地工具；同一对话内后续追问无需重复 `@`。子代理模式（`delegate` / `install-rule`）请在 `--mention <应用名>` 中填同一个名字（不带 `@`）。
> - **主 Agent 自动调用的前提**：完成第 6 步 `gemlatch install-rule` 后，务必在 Antigravity / Claude Code / Cursor 中**新开一个对话**，全局规则才会加载并开始自动派单。
> - **想按需触发而不是常驻？** 给 `gemlatch install-rule` 加上 `--mode skill`，会写入 `SKILL.md`（Claude Code / Antigravity / `~/.agents/skills`）而非常驻规则。日常对话不占用上下文，只有你明确说"用 gemlatch""委派给 gemini"时才会触发。

> **排障提示**：模式一（本地 Coding Agent）请运行 `gemlatch doctor --skip-cdp` 检查本地网关（Windows 检查公网 HTTPS 隧道连通可运行 `.\scripts\verify-public.ps1 -FullSmoke`）；模式二（`--enable-delegate`）全链路排查请直接运行 `gemlatch doctor`。

## 两种模式

### 本地 Coding Agent（默认安全模式）

通过官方 Streamable HTTP MCP 与 Gemini 网页端讨论本地仓库，零浏览器自动化。默认模式在 `--root` 下开放 **8 个沙箱工具**，包括用 `safe_patch`（`create: true`）新建文件、用 `scoped_exec` 执行白名单命令，以及用 `rollback_last` 从原子快照恢复。运行 `gemlatch workspace set <dir>` 无需重启即可切换项目。详见 [docs/reference.md](docs/reference.md)。

- **保留协议结构的密钥脱敏**在 v0.6.0 中默认开启，由 `[redaction]` 在 `allowlist.toml` 中配置。读取工具默认拒绝打开 `.env*`、`id_rsa*`、`*.pem`、`*.key` 等敏感文件。`safe_patch` 拒绝引入 `[REDACTED` 占位符的写入。
- **写入围栏**通过 `safe_patch` 应用 `allowed_write_globs` 和 `forbidden_paths`。需要**乐观并发控制**时，将 `batch_read` 的 `sha256:<16hex>` 文件头中的 16 位十六进制值传给 `expected_sha256`，可在整批写入前拒绝基于旧版本的修改。
- **外部只读根目录**通过 `--read-root <alias=DIR>` 配置，现支持 `workspace_snapshot`、`code_outline`、`code_search` 和 `batch_read`。支持渲染 MCP `ImageContent` 的客户端也可用 `--enable-read-image` 启用 `read_image` 读取这些目录。
- **声明行范围**由 `code_outline` 输出，使用零 C 依赖的纯 Rust 解析器，为 Rust 和 TS/TSX 声明提供从 1 开始计数的 `Lstart-Lend` 行范围。`git_diff` 添加带预算的 **`[SYMBOL SUMMARY]`**，标记公开 API 变更。
- **确定性预检**通过 `workspace_snapshot(include_preflight=true)` 启用，无需调用 shell 即可检查 Git 状态、项目清单和锁文件，以及 CI 工作流触发条件。

### 子代理模式（`--enable-delegate`）

此模式额外提供 `get_pending_task`、`report_task_done` 和本机回环 Chrome CDP，让 Claude Code、Cursor 或 Antigravity 单命令派单。`gemlatch delegate --attach <FILE>` 可将本机图片、PDF 或文档直接发送到 Gemini 网页端。工具调用走官方 MCP，主代理等待期消耗 `0` Token，完工默认收到最多 3 KiB 的 JSON 报告。凭证由已登录的浏览器处理。检测到登录拦截、CAPTCHA 或 Allow/Deny 确认卡片时立即返回 `needs_human`（退出码 `4`）。`--approval-timeout-sec` 仅作兼容保留。运行 `gemlatch doctor` 可检查网关、委派模式、Chrome CDP 与 Gemini 网页端就绪情况。详见 [docs/delegate-guide.md](docs/delegate-guide.md)。

- **Task 模式推理强度选择（`--task-reasoning auto|everyday|deep`）**：自动或按任务显式选择 `Everyday help`（`Hydrogen`）与 `Deeper analysis`（`Neon`），发送前强制验证 Task 模式与目标模型（不符即以退出码 `13` 拒发）。
- **验收重试**按任务和 `acceptance_attempt`（默认 `1`）去重。修复后，将回执中的 `next_acceptance_attempt` 作为新一轮 `acceptance_attempt` 提交。只读模板 `recon` 和 `review` 使用文字验收条件。
- **工作树隔离**通过 `--isolate` 从 `HEAD` 或 `--base-ref` 在仓库外创建干净的 `git worktree`。用 `--export-patch-only` 导出补丁，或用 `--share-cargo-target` 复用原有的 Cargo 构建目录。任务提交改动后，报告包含 `isolation_branch`、`commit_sha` 和 `git cherry-pick` 命令。失败任务的补丁保存在 `.runtime/<port>/reports/`。
- **后台执行**通过 `--detach` 启用，返回任务 ID 和后台 worker PID。`gemlatch wait <task_id>` 通过回环接口读取报告，主代理等待期消耗 `0` Token。崩溃后，网关会回收孤立租约。
- **任务级写入围栏**通过 `--allow-write` 与 `--forbid-write` 在网关写入围栏的基础上进一步限制 `safe_patch`。
- **全局模型冷却**状态跨工作区持久化。派单遇到限流会返回 `rate_limited`（退出码 `15`）和 `retry_after_sec`。
- **`@mention` v2 加固与 Windows Edge 自动回退**：拆分提示准备/提交并增强 `mention_chip` 校验与 `selectors.toml` 覆盖；`scripts/start-chrome.ps1` 默认打开 `https://gemini.google.com/app?hl=en`，未检测到 Chrome 时自动回退到 Microsoft Edge（独立 `gemlatch-edge-profile`）。

### 蜂群模式 / Swarm Mode（`v0.7.0` — 最高 8 路并发子代理）

无需额外公网隧道或改动工作区，**仅凭单个本地 GemLatch 网关与同一条 `/mcp/<key>` 端点**，即可将你的 Gemini 网页端扩展为严格隔离的并发子代理蜂群（默认仍保持串行 `--max-parallel 1`）：

- **单任务独立并发 + 增量唤醒（`gemlatch delegate --concurrent`）**：Antigravity / Claude Code / Cursor 可在同轮并行启动多条独立后台委派，**任意一个子任务完成立刻返回并唤醒主 Agent 推进下一步，其余任务继续在后台运行**，彻底消除批处理木桶效应（并发写任务须配合 `--isolate`，且不可与 `--force`、`--continue` 或 `--tab-url` 同用）。
- **声明式 DAG 批量蜂群编排（`gemlatch delegate-batch --max-parallel 1..=8`）**：Manifest v2 支持 `depends_on` DAG 依赖编排、`exclusive_group` 互斥组、`access: "read_only" | "write"` 读写权限分层、`allow_write` 重叠预检，以及多个隔离写任务共享的固定 `base_head` SHA。
- **全链路零串线隔离保障**：
  - **单一端点按 `task_id` 强制路由**：全量 MCP 工具 schema 新增可选 `task_id` 参数（并发模式下必填），每次工具调用、心跳、写围栏与取消都 fail-closed 绑定到对应任务的专属 `AgentTools` 实例。
  - **工作树写根硬围栏**：并发隔离写任务即便在网关开启 `--unrestricted-fs` 时，仍强制锁定写入边界在各自 worktree 根内，互不污染且不影响主仓库。
  - **跨进程 CDP 标签页原子租约与前台派发锁（`cdp_lease`）**：自动租约空闲 `/app` 页或通过 `/json/new` 自动开新页；仅对切模式/选模型/`@mention`/发送的短阶段做跨进程串行加锁与错峰（`GEMLATCH_SWARM_STAGGER_MS`，默认 `2000ms`），发完即刻释放焦点让全部标签页真正并行生成与并行调工具；会话按任务隔离持久化于 `.mcp-trash/delegate-sessions/<task_id>.json`。
  - **检查点断点续跑与防重放保护**：批次断点持久化在 `.runtime/<port>/batches/<batch_id>.json`（达到 `64 KiB` 的 v2 清单外置 `<sha256>.manifest` 并校验哈希）；遇限流（`15`）、CAPTCHA、登录门或 Allow/Deny 确认卡（`4`）立即全局暂停新派发并保全已完成结果；发送状态不明记为 `send_state_unknown` 永不自动重发。

```bash
# 单任务并行后台派发（每完成一个即立刻唤醒主 Agent 推进下一步）
gemlatch delegate --task-file .gemlatch/recon-a.md --template recon --task-reasoning everyday --concurrent --format json
gemlatch delegate --task-file .gemlatch/review-b.md --template review --task-reasoning deep --concurrent --format json

# 声明式 DAG 批量蜂群（最高 8 并发）+ 断点检查与续跑
gemlatch delegate-batch --batch-file .gemlatch/batch.json --max-parallel 4 --format json
gemlatch delegate-batch --resume <batch-id> --format json
gemlatch task batch-status --summary
gemlatch task batch-status <batch-id>
gemlatch task batch-cancel <batch-id> --abort-inflight
```

> [!IMPORTANT]
> - **升级启用蜂群模式前请刷新一次 Custom App**：由于所有 MCP 工具 schema 新增了可选 `task_id` 参数，老用户在使用 `--concurrent` 或 `--max-parallel > 1` 前，请先在 Gemini Web **Developer Mode 中刷新并重新保存一次 Custom App**。
> - **平台并发与限流风险提示**：`1..=8`（默认 `1`）仅是 GemLatch 的本地工程并发上限（建议只读 Hydrogen 用 `4–6` 路、隔离写任务用 `2–4` 路、Neon 深度任务用 `2–3` 路）；Google 并不保证或允许任何特定的多标签页并发数，平台配额与风控限制会动态变化。一旦遇到限流（`15`）、人机校验（CAPTCHA）、登录提示或 Allow/Deny 确认卡片（`4`），调度会立即暂停新派发并交由人工处理。

## 文档索引

| 文档 | 说明 |
|---|---|
| [docs/setup.md](docs/setup.md) | 预编译包、源码构建、Windows 脚本、ngrok/cloudflared 隧道、Gemini 绑定步骤、测试与排障 |
| [docs/reference.md](docs/reference.md) | 双模式架构、8 个默认与 4 个选配工具、`allowlist.toml` 与 `extra_read_roots`、密钥脱敏、写入围栏、比较并交换（CAS）、符号摘要与预检 |
| [docs/delegate-guide.md](docs/delegate-guide.md) | Chrome 136 CDP 配置、`--ui-mode` 与 `--web-model` 门禁、验收、交叉审查、批量队列、`--isolate`、`--detach` 与 `wait`、退出码（含 `15`）和 `selectors.toml` |
| [docs/internal/cdp-findings.md](docs/internal/cdp-findings.md) | 内部开发参考：Chrome CDP 协议契约与 Gemini Web DOM 选择器基线 |
| [examples/README.md](examples/README.md) | 多语言 `allowlist` 变体、宿主 Agent 委派规则与派单脚本模板说明 |
| [CHANGELOG.md](CHANGELOG.md) | 版本发布历史与逐版变更记录 |

## 配套项目

| 项目 | 用途 |
|---|---|
| GemLatch | 面向本地编程和 Gemini Web 多模态委派的单二进制 MCP 网关。 |
| OrchRuntime | 基于 SQLite 的 DAG 调度，支持 Codex 与 GemLatch 并行任务。 [DicSeek/orch-runtime](https://github.com/DicSeek/orch-runtime) |
| tracejit | 确定性仓库预检、加密轨迹和发布合规门禁。 [DicSeek/tracejit](https://github.com/DicSeek/tracejit) |
| mergetx | Rust 声明级三路合并、Cargo 校验和 Git 引用原子推进。 [DicSeek/mergetx](https://github.com/DicSeek/mergetx) |

## 开源协议

本项目基于 [GNU GPLv3](LICENSE)（`GPL-3.0-only`）开源。


### v0.6.6 恢复与资源限制

隔离任务在清理前保存并验证包含二进制内容的本地私有恢复补丁，使用单个交付提交包含任务范围内的完整改动。无法完成保全时返回 `artifact_status`、`retained_worktree` 和 `preservation_error`，并保留工作树。`/health` 与 `gemlatch doctor` 可查询未完成回滚和托管任务恢复诊断。未完成回滚会阻止其他写入；使用记录的快照 ID 重试 `rollback_last`，先补偿到操作前状态，再显式重试完整回滚。

同一规范工作区由一个网关实例持有，跨端口同样约束。输入、队列和持久化记录受预算限制，超限时保留已有有效状态。期限、私有产物保留和恢复操作见[参考文档](docs/reference.md#v066-recovery-and-resource-policy)与[委派指南](docs/delegate-guide.md)。
