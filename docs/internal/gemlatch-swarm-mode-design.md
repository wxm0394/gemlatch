# GemLatch 蜂群模式设计方案

**状态**：实施设计

**范围**：在现有 `delegate-batch` 上增加用户显式选择的并发派发能力。串行模式保持默认，并发能力仅在本地网关、浏览器和工作区边界能够隔离各 worker 时启用。

**基准**：审阅仓库版本 `0.6.8` 中的 `src/delegate/batch.rs`、`src/delegate/watchdog.rs`、`src/task_bus.rs`、`src/main/server.rs`、`src/main/managed.rs`、`src/runtime_state.rs`、`src/delegate/worktree.rs`、`src/delegate/session.rs` 与 MCP 工具路由。实现开始前应重新确认这些入口及当前版本。

## 1. 执行摘要

蜂群功能可行，但无法通过给当前批处理循环增加 `join_all` 或 semaphore 就安全上线。当前单任务假设贯穿任务领取、MCP 工具上下文、写围栏、工作区切换、托管恢复、CDP 标签页选择和会话持久化。任何一层仍共享“当前任务”状态，都可能让一个 Gemini worker 对另一个任务读写或验收。

建议先增加一个显式并发参数，默认 `1`。首版把配置最大值限制为 `4`（合法范围 `1..=4`），并将它定义为 GemLatch 的工程保护上限。Google 没有公布多标签页并发安全值或保证某一并发数不会触发限额；这个实现上限不是平台承诺，也不能消除账号额度、产品界面变化或服务政策风险。

首版只并发执行清单中明确列出的独立任务，不自动拆解提示、不自动合并代码、不自动重试结果不明的网页发送。写任务各自从同一个固定 Git base SHA 建立隔离 worktree，独立报告并保留交付物，由用户或上游代理审查和整合。

## 2. 审计结论

### 2.1 当前行为

- `src/delegate/batch.rs` 逐项调用 `execute_delegate_internal`，目前是串行队列。`--stop-on-error` 会在阻断类错误和限流时停止剩余派发。
- `TaskBus` 的 `active_task_id`、活动任务写围栏、工具心跳归属和状态报告存在“一个活动任务”的语义。MCP 请求只有在具体工具参数中带 `task_id` 时才能关联任务，普通工具目前没有统一的强制任务上下文。
- MCP 服务共享 `McpServer` 和 `AgentTools`。文件工具按服务当前工作区解析路径。托管执行会替换当前工具实例及工作区，不能安全承载多个同时活动的隔离工作区。
- `WorkspaceManager` 的根切换在活动任务、工具调用或托管租约存在时拒绝操作。`RuntimeState` 使用一个 `isolation_lease.json`、一份 `worker_health.json` 和一份恢复诊断。
- `select_or_open_tab` 从可用 CDP targets 选取 Gemini 标签页，当前没有 worker 级目标预留。并发执行可能选择相同标签页。
- `delegate-session.json` 是工作区级单文件。并发写入会相互覆盖，并使 `--continue` 指向错误会话。
- 当前批报告保存各项状态，已有退出码聚合和优先级。蜂群需要定义部分完成、取消和全局暂停时的持久化及 CLI 输出语义。
- `report_task_done` 验收防重入（`begin_acceptance` + `acceptance_attempt`）、按 `task_id` 定向取消（`ExecutionGuard::cancel_task`）以及慢确认单次发送（`submit_once`）已在 `v0.6.8`（`fd3b7fe`）修复；仍存在的并发阻断集中在 `TaskBus` 单活跃任务假设与单心跳、单 `AgentTools` 全局替换、`RuntimeState` 单租约/单健康文件、`monitor_managed_tasks` 中的 `guard.cancel_all()`、`workspace_lock.retain(...)` 误释放其他活跃 worktree 锁，以及本地 `unrestricted_fs = true` 时隔离 worktree 缺少写根约束。

### 2.2 关键风险

| 风险 | 现状成因 | 必要控制 |
| --- | --- | --- |
| 任务串线 | 任务总线和工具调用默认推断唯一活动任务 | 每个 worker 固定 task ID，所有 MCP 调用校验该 ID |
| 文件写错工作区 | 单一共享工具实例与工作区切换 | worker 专属 MCP 会话和专属隔离根 |
| 修改互相覆盖 | 共享根或动态基准创建 worktree | 所有写任务使用提交前固定的同一 base SHA |
| CDP 标签页冲突 | 没有目标预留和跨进程锁 | 发送前原子预留专属 Gemini target |
| 会话续接串线 | 单一会话 JSON 文件 | 按 task/worker 保存会话并原子更新 |
| 恢复误删/误终结 | 单租约及活动任务式 watchdog | 按任务索引租约、健康记录、取消令牌和恢复流程 |
| 重复发送或验收 | 不确定的 UI 发送确认及重复终结请求 | 发送阶段持久化、明确幂等键、验收一次性状态机 |
| 限额或安全检查 | 平台限额动态变化，无公开并发保证 | 仅使用用户已有登录会话；识别阻断后暂停新任务并交由用户处理 |

## 3. 产品目标与边界

### 3.1 目标

1. 保持现有清单结构和默认串行行为。用户通过 `--max-parallel N` 显式开启并发。
2. 有界调度多个独立任务，记录每项状态，支持部分完成和中断后的检查。
3. 防止 worker 之间共享错任务、Gemini tab、工作区或会话。
4. 遇到平台限流、CAPTCHA、登录门、Allow/Deny 卡、CDP 故障或网关失联时，保全已完成结果并停止派发新任务。
5. 可审查、可恢复，交付产物不自动进入原始工作区。

### 3.2 首版明确不包含

- 自动把一个自然语言请求规划为多个子任务。使用者需在 manifest 中拆分任务并描述依赖关系。
- 自动将多个 worker 的提交合并到主分支。
- 使用额外账号、代理、浏览器指纹或其他手段规避额度、人机校验或服务控制。
- 同一任务由多个网页代理共同编辑同一个 worktree。
- 自动重新发送发送结果不明的提示。
- 启用并发数高于 `4` 的正式支持。

## 4. 用户接口

### 4.1 CLI

建议增加：

```text
gemlatch delegate-batch --batch-file .gemlatch/batch.json --max-parallel 4
```

- `--max-parallel` 默认 `1`，合法值为 `1..=4`。非法值在派发任何任务前失败。
- manifest 中可提供 `max_parallel` 作为可复用的批次设置；命令行参数覆盖 manifest。
- `--stop-on-error` 表示非成功终态后停止排入新任务。已运行任务继续到安全检查点或明确取消，不能用它们覆盖已写入的报告。限流、人工处理、安全卡片和网关/CDP 阻断无论该参数如何设置，都暂停新派发。
- `delegate-batch` 的默认并发仍为 `1`，退出码继续使用现有批次优先级聚合。蜂群部分成功时，批状态为 `partial`，退出码取各任务中最高优先级的非零结果。

### 4.2 Manifest 示例

保留现有 `mode` 字段用于聊天会话模式（`"new"` | `"continue"`），读写与隔离语义由 `template` 配合 `access` / `isolate` / `allow_write` / `forbid_write` / `depends_on` / `exclusive_group` 表达：

```json
{
  "batch_id": "docs-refresh",
  "max_parallel": 2,
  "stop_on_error": true,
  "tasks": [
    {
      "id": "api-docs",
      "prompt": "仅更新 API 使用文档……",
      "template": "build",
      "access": "write",
      "allow_write": ["docs/api/**"],
      "acceptance": ["cargo check --locked"]
    },
    {
      "id": "user-guide",
      "prompt": "仅更新用户指南……",
      "template": "build",
      "access": "write",
      "allow_write": ["docs/guide/**"]
    },
    {
      "id": "independent-review",
      "prompt": "只读审查本次文档变更……",
      "template": "review",
      "access": "read_only"
    }
  ]
}
```

### 4.3 拆分原则

- 并行任务应具有清楚的文件边界、输入和交付定义。凡是一个任务依赖另一个任务的未提交改动，均应使用串行依赖阶段，或由上游先形成可固定的输入提交。
- 每项可声明 `depends_on`（引用同批次任务 ID；预检校验存在性与无环），仅在全部依赖任务成功后启动。
- 保留 `mode: "new" | "continue"` 向后兼容。蜂群并发写任务（`access: "write"` 或写模板）自动强制 `isolate = true` 并从批次预检固定的同一 `base_head` 建立独立 worktree；只读任务（`access: "read_only"` 或 `recon`/`review` 模板）必须使用无写权限工具实例且禁止写围栏或验收命令。
- 同一 `exclusive_group` 或存在重叠显式写入边界的任务由调度器自动错开串行，避免互相冲突。

## 5. 目标架构

```mermaid
flowchart LR
    C[delegate-batch 调度器] --> Q[持久化批次清单与检查点]
    Q --> W1[Worker 1 上下文]
    Q --> W2[Worker 2..4 上下文]
    W1 --> M[单一 /mcp/secret_key 按 task_id 路由]
    W2 --> M
    M --> T[任务总线按 task_id 隔离]
    W1 --> L[CDP 前台派发互斥锁]
    W2 --> L
    L --> B1[预留/自动打开 Gemini 标签页 1]
    L --> B2[预留/自动打开 Gemini 标签页 2..4]
    M --> R1[固定 base SHA + 写边界锁定的 worktree 1]
    M --> R2[固定 base SHA + 写边界锁定的 worktree 2..4]
    W1 --> O[批次报告与独立交付物]
    W2 --> O
```

每个 worker 包含唯一 task ID、专属 `AgentTools` 实例与工作区根、Gemini target 租约、独立浏览器会话文件、取消令牌、健康心跳、租约记录和报告路径。调度器只负责就绪队列、并发槽位、CDP 前台派发互斥和批次状态，不通过全局可变“当前任务”推断 worker 身份。

### 5.1 MCP 任务上下文

- 保留网关单一 `/mcp/{secret_key}` Streamable HTTP 入口（适配 Gemini Web Custom MCP App 单静态公网隧道 URL 与单一 `@mention` 的实际约束；`/local/*` 仍严格限制 loopback）。
- 在全部 MCP 工具参数 schema 中增加可选 `task_id` 字段（单任务/手动聊天保持可选以 100% 兼容；蜂群或多活跃任务模式下强制必填）。修改工具 schema 后，用户需在 Gemini Web Developer Mode 重新刷新/保存一次 Custom App。
- `McpServer` 维护按 `task_id` 索引的 `AgentTools` 注册表。每次工具调用在执行前校验 `task_id`、任务状态与注册表绑定；缺失、过期、已终结或不匹配时 fail-closed 拒绝，绝不回退到最新活动任务。
- `get_pending_task` 和 `report_task_done` 继续显式携带 `task_id`，并在蜂群模式下由触发提示与协议说明明确要求每个工具调用携带 `task_id`。所有文件、Git、shell 与验收工具均从同一绑定的 `AgentTools` 实例执行。
- 多任务期间禁用隐式 `active_task_id()` 路由。管理面接口返回活跃任务集合、租约列表和批次检查点状态。

### 5.2 任务总线

- 将 `active_task_id` 的关键调用点替换为 `task_id` 明确输入。读写围栏、取消、心跳、完成通知和 in-flight 计数均按 `task_id` 独立聚合。
- 支持受控多活跃任务并发（首版上限 `4`），任务历史和终结任务继续存放于共享持久化 store。写入使用现有 writer lock 和原子持久化。
- `report_task_done` 按 task ID 幂等。终结状态不可被迟到调用覆盖；验收启动、运行、成功或失败必须持久化为单次状态迁移。重复请求返回已记录结果，不再次运行命令。
- 工具取消必须按目标 task ID 取消。不得使用“当前活动任务”替代调用者指定的 ID。
- 心跳字段按任务记录 `in_flight_calls`、完成次数、验收状态、最近工具及时间戳；worker 健康记录按 task ID 独立落盘。

### 5.3 MCP 与工作区隔离

- 每个并发写 worker 使用独立 worktree 和独立 `AgentTools`。共享的只读配置可复用；可变工作区上下文（`mutation` 锁、`snapshots`、`ledger`、`cargo_target_dir`）不得共享。
- 即使网关运行在 `--unrestricted-fs`（如本地 Route B），隔离 worktree 的 `AgentTools` 仍强制开启**写根 containment 锁**：`safe_patch`、`rollback_last` 和命令默认/子路径 cwd 不得越界写入原始仓库或其他 worker 的 worktree。
- 每个并行写任务基准从批次准备阶段解析出的同一个 base SHA，之后所有 worktree 均使用这个 SHA，而不是逐项读取可能变化的 `HEAD`。
- worktree、报告、验收执行和恢复工件按 task ID 命名，并验证 task ID 与分支、路径之间的绑定。
- `WorkspaceManager` 在多任务期间不热切换 `self.current`，并为所有活跃租约的原始根与 worktree 根共同持有 `WorkspaceLock`，释放单个任务时不得误释放其他活跃任务持有的锁。
- 并发验收命令运行在各自 worktree。私有 Cargo target 默认独立外置；高并发 Rust 写任务时用户可显式启用 `share_cargo_target` 或控制并发写数以权衡资源占用。

### 5.4 CDP 标签页租约与前台派发锁

- 增加按 `cdp_port` 维度的跨进程 **CDP 前台派发互斥锁（UI dispatch lock）** 与短暂错峰（约 2–3 秒）：仅把 `activate_tab` / `bring_to_front` / `ensure_ui_mode` / `ensure_web_model` / `attach_files` / `@mention` 发送这一短阶段串行化，避免多 worker 互抢 Chrome 前台焦点；发出后各标签页的模型生成观测与 MCP 工具调用完全并行。
- 标签页获取采用**原子租约 + 自动开页**：预检 CDP 与登录态后，优先原子租约空闲的 `/app` 标签页；数量不足时在派发锁保护下通过 CDP `/json/new` 自动打开新 Gemini 标签页并立即登记原子跨进程 target lease（含 `cdp_port`、`target_id`、`task_id`、`pid`、`process_identity`、`expires_at` 及内核文件锁）。
- 活动 lease 中的 target 不得被其他 worker 选择或抢占。预留锁故障或登录/CAPTCHA 阻断时 fail-closed 并停止新增 worker。
- 成功打开的新 tab 由对应 worker 独立拥有。仅该 worker 可在发送前失败时关闭自己创建且尚未交付的 tab。`--continue` 只读取本 worker 按 task ID 保存的会话。

### 5.5 浏览器会话持久化

- 将 `.mcp-trash/delegate-session.json` 扩展为版本化目录结构或 task-specific 文件，例如 `.mcp-trash/delegate-sessions/<task_id>.json`。
- 会话记录包括 task ID、batch ID、target ID、chat URL、model、UI 模式和更新时间。原子写入并校验 URL 属于预期 Gemini host。
- 现有单文件旧格式保持可读。升级时仅将其作为串行模式的默认续接会话，不能让旧格式参与并行 worker 的会话解析。

## 6. 批次调度与状态

### 6.1 状态模型

批次：`created` → `running` → `completed`、`partial`、`paused`、`failed` 或 `cancelled`。

任务：`queued` → `preparing` → `running` → `completed`、`completed_unreported`、`failed`、`rate_limited`、`needs_human`、`cdp_unavailable`、`cancelled`、`timed_out`。

批次 paused 是可恢复状态。任务状态必须反映网页和工具侧最后已知结果，不得因进程退出把未知发送状态标记为未发送。

### 6.2 派发算法

1. 完整解析并校验 manifest、提示预算、ID 唯一性、模型与模式、依赖和写入边界。任何结构错误在首个网络或 CDP 写操作前报告。
2. 生成 `batch_id`，解析并固定所有写任务共用的 base SHA，预留所需 Gemini targets，持久化批次初始检查点。
3. 最多启动 `max_parallel` 个 worker。worker 完成或进入可终结状态后释放槽位，再取下一项。
4. 每次状态迁移和结果落盘均更新检查点。进程中止时，通过 `gemlatch task batch-status <batch-id>` 查看并通过 `batch-resume` 明确恢复。
5. 遇到全局暂停原因时，将批次设为 `paused`，不再启动排队任务。已在网页生成中的 worker 可等待用户决定继续观察或取消。
6. 完成或停止后聚合全部已知任务结果，先写批报告，再释放可安全释放的 target/worktree 租约。未确认或恢复失败的工件保留供人工处理。

### 6.3 限流与人工事件策略

- 一个 worker 报告 Gemini 限流时，设置批次级冷却状态并停止所有新提示派发。尊重检测到的 `retry_after_sec`，并允许用户选择稍后继续。
- CAPTCHA、登录门、Allow/Deny 卡立即暂停整个批次并发出本地提示。仅由用户在浏览器中处理，不模拟点击、不换账号、不切代理。
- 某 worker 的 CDP target 断开或页面状态不明时，暂停批次并保存其他 worker 已完成报告。只有确认其他 worker 仍在各自 target 和 lease 中时才允许它们继续；首版推荐对整个批次统一暂停以降低恢复复杂度。
- 对确认弹窗延迟、超时或 CDP 断连造成的发送不确定状态，不得自动重发。记录 `send_state_unknown`，供用户在 Gemini 页面核实。
- 用户明确 `resume` 后重新探测账号和目标状态。恢复时不得重放已经确认发送的提示。

## 7. 持久化、恢复和取消

### 7.1 批次检查点

建议使用版本化文件 `.runtime/<port>/batches/<batch_id>.json`，包含：

- schema version、batch ID、创建/更新时间、状态、最大并发和固定 base SHA。
- manifest 摘要或原始 manifest 的安全副本、manifest hash、任务 ID 与数组顺序。机密字段应遵循现有 redaction 规则。
- 每项 task ID、状态、exit code、报告路径、target lease、worktree/branch、worker PID 与 identity、最近心跳、发送阶段和错误摘要。
- 已发生的暂停原因、冷却截止时间、用户恢复记录和报告路径。

使用临时文件加原子 rename 更新。文件写入受大小、任务数和报告存储预算限制。

### 7.2 租约集合

- 将单个 `isolation_lease.json` 扩展成由 task ID 索引的集合，或每 task 一个不可冲突的 lease 文件。推荐独立文件，减少并发读改写冲突。
- 向后兼容旧版单租约格式，升级期间若旧租约仍活动，拒绝开启蜂群，而不是猜测其 worker 数量。
- watcher 对每个 lease 独立检查 PID identity、健康心跳、任务快照和报告状态。只清理身份匹配且恢复产物验证通过的工作区。
- 恢复流程必须限定在该 task ID 的 worktree、MCP 调用和 target。一个 worker 超时不得取消、完成或清理其他 worker。

### 7.3 取消

- 用户可取消单项或整个批次。批次取消时不再派发新项，对每个运行任务按 ID 发出取消 token。
- 取消不等同于安全删除。先等待 worker 退出与 in-flight 工具收敛，保存最终报告及 recovery patch，再按现有安全策略回收 worktree。
- worker 不退出或保存失败时保留隔离目录和租约，并在报告提供诊断路径。

## 8. 报告与命令体验

`BatchDelegateReport` 增加 `max_parallel`、固定 `base_head`、`paused_reason`、`checkpoint_path` 和批次状态。每项报告增加 target、isolation branch、发送阶段、task report path 和恢复工件状态。不得在输出中暴露本地认证密钥或完整浏览器内部 URL 参数。

建议增加只读状态命令：

```text
gemlatch task batch-status <batch-id>
```

只有检查点协议和发送幂等实现完成后，才增加显式恢复命令：

```text
gemlatch delegate-batch --resume <batch-id>
```

部分完成的 JSON 报告必须保留所有已知任务结果。CLI 紧凑输出可以截短摘要，但不能删除状态未知或仍持有租约的任务。

## 9. 实施阶段与交付顺序

### 阶段 0：并发前置缺陷修复

- 修复并覆盖任务完成幂等、验收单次执行、精确 task ID 取消、UI 发送不确定后的防重复发送。
- 搜索并移除并发路径对“最新活动任务”的隐式依赖。
- 明确共享 endpoint 下 MCP session 与 task ID 的认证绑定方法。

**退出条件**：两个故意交错的模拟 worker 无法互相领取、写入、结束或取消任务。

### 阶段 1：隔离数据模型和批次持久化

- 为 runtime 新增批次检查点、按 task ID worker health 和租约集合。
- 支持读旧版单租约与会话格式，原子升级和故障保留策略明确。
- 在串行模式接入检查点，验证重启后任务状态可读取且报告可恢复。

**退出条件**：串行批次行为与旧版一致，崩溃恢复不会漏任务或删除未保存产物。

### 阶段 2：每 worker MCP 与工作区隔离

- 工具调用增加强制 task context。
- 每个 worker 绑定专属 `AgentTools`、任务总线上下文、mutation lock 和取消令牌。
- 每个写任务从同一个 base SHA 创建 worktree。读任务无写权限。

**退出条件**：隔离测试显示并发调用只触达各自 checkout 与任务记录。

### 阶段 3：CDP target 预留与会话隔离

- 实现跨进程 target 租约和碰撞恢复。
- 以 task ID 隔离会话持久化。
- 在清单预检时确认可用 target 数量至少等于实际并发需求。

**退出条件**：多个 worker 不会连接相同 target；崩溃后失效 lease 可安全回收，活 lease 不可抢占。

### 阶段 4：有限并发调度器

- 增加 `--max-parallel`，默认 1、最大 4（`1..=4`）。
- 实现有界 worker pool、批次级阻断暂停、部分报告和状态查看。
- 不实现自动拆任务、自动代码合并或未知发送自动重试。

**退出条件**：并发 1 的回归与原实现一致，并发 2 满足隔离、暂停和结果保全矩阵。

### 阶段 5：内测与小批发布

- 先用模拟 Gemini UI/CDP fixture 验证路由和恢复，再由用户在自有账号上选择非关键、彼此独立的小任务试用。
- 收集限流、CAPTCHA、target、消息发送和恢复事件统计。统计仅保存在本地。
- 默认值继续保持 1。提升最大值必须基于实际兼容性验证、独立的资源压力分析和官方允许的产品使用方式。

## 10. 验证矩阵与验收

实现应增加针对性自动化测试。以下属于上线验收项，不要求在本设计文档阶段运行。

| 场景 | 预期结果 |
| --- | --- |
| 未传并发参数 | 串行运行，行为与现有批次一致 |
| 并发值为 0 或大于 4 | 预检失败，未发送任何提示 |
| 任务 ID 重复、清单损坏、依赖环 | 预检失败，不创建 worker |
| 两个任务各自报告与工具调用交错 | 工具、心跳、验收和取消始终按 task ID 定向 |
| 两个写任务并发 | 两个独立 worktree，且由同一 base SHA 创建 |
| 任务 A 超时或失败 | 任务 B 不被取消、终结或清理 |
| 重复 `report_task_done` | 返回同一验收结果，不重复运行验收命令 |
| 两个 worker 同时扫描 CDP targets | target lease 唯一 |
| 可用空闲 `/app` target 数小于并发数 | 自动在派发锁下新开标签页并原子租约；CDP 不可用或登录阻断时 fail-closed |
| 隔离写 worker 在 `unrestricted_fs=true` 下尝试写入 worktree 外绝对路径 | 写根 containment 拒绝修改，原仓库不受影响 |
| 多个 worker 并发执行发消息阶段 | CDP 前台派发锁串行化选模式/模型/`@mention`/发送，不互抢焦点 |
| 限流发生在一个 worker | 停止新派发，写入 `paused` 和冷却信息 |
| CAPTCHA、登录门或审批卡 | 批次暂停并提示用户，未自动操作页面 |
| 消息发送超时或 CDP 中断 | 状态标记未知，恢复时不自动重发 |
| 网关进程在任意检查点退出 | 已完成结果可读取；活动 lease 保留到安全恢复 |
| worktree 回收或 patch 保存失败 | 保留工作区并生成可定位诊断 |
| 报告超过预算 | 先保留关键 task status、租约和恢复信息，再截短非关键摘要 |
| 旧版 lease/session 文件存在 | 串行兼容；旧运行租约阻止启动蜂群 |

### 发布验收条件

1. 默认串行的 CLI、manifest、退出码和报告兼容现有用户。
2. `max_parallel=2..=4` 时任务、工具上下文、工作区写边界、浏览器标签页、健康状态和恢复租约均独立。
3. 全局暂停事件不会触发新消息派发；所有已知结果可见且可恢复。
4. 未出现跨任务完成、取消、验收、写入或清理的测试失败。
5. 文档明确平台并发额度未知，没有将 GemLatch 上限表述为 Google 允许或安全保证。

## 11. Gemini 网页端并发与账号风险

Gemini 的网页用量限制会动态变化，受模型、提示复杂度、上下文长度以及使用的功能影响。Google 对用户公布额度和重置说明，但没有公布同一账号多标签页同时提交的“安全数量”，也没有给出“两个并发必定不会触发风控”的保证。

因此，GemLatch 的 `--max-parallel`（默认 `1`，上限 `4`）只限制本地程序能启动的 worker 数。它不能预测当日剩余额度或判定平台是否会把请求纳入更严格检查。用户的单任务使用顺畅不能推出并行用量风险为零。蜂群应遵循用户正常账号会话和产品交互，遇到限流或验证即停下来等待账号使用者处理，不做规避。

规则和产品额度会变化。实现者在发版前应复查 Google 最新官方说明。

## 12. 官方资料

- Gemini Apps 用量限制说明：[Gemini Apps limits & upgrades](https://support.google.com/gemini/answer/16275805?hl=en)
- Google 服务条款：[Google Terms of Service](https://policies.google.com/terms?hl=en)
- Google Generative AI Prohibited Use Policy：[Generative AI Prohibited Use Policy](https://policies.google.com/terms/generative-ai/use-policy?hl=en)
- Gemini Custom Apps 与 MCP 连接说明：[Connect Gemini Apps to custom apps](https://support.google.com/gemini/answer/17209137?hl=en)
- GemLatch 当前批量派发入口：`src/delegate/batch.rs`
- GemLatch 当前任务总线：`src/task_bus.rs`
- GemLatch 当前托管租约与恢复：`src/main/managed.rs`、`src/runtime_state.rs`
- GemLatch 当前 CDP 派发与 worker 流程：`src/delegate/watchdog.rs`

