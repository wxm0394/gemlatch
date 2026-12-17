# Gemini Web 自动切换 Task 模式修复方案

> 文档状态：待实施  
> 编写日期：2026-12-12  
> 基线：`main` / `4af086a`（v0.6.4）  
> 问题：`gemlatch delegate --ui-mode task` 未将 Chat 切换为 Task，随后按门禁拒发并退出。

## 1. 结论与边界

问题成立。自动切换逻辑仍然存在，但当前 DOM 适配层仍按旧版 `Chat` / `Task` 分段按钮查找控件；控件结构或标签变化后，查找和状态识别失效，最终触发 `gate_mismatch`。

用户提供的探测输出为：

```text
TASK_SWITCH: {'found': False, ...}
PRE-SEND: ui_mode=chat, web_model=, url=https://gemini.google.com/devmode
UI mode is not task: chat
```

需要区分两条链路：

- 主程序：`gemlatch delegate`，默认打开 `https://gemini.google.com/app`，在 `ensure_ui_mode` 内尝试切换。
- 外部探测脚本：截图中的 `/devmode`、`TASK_SWITCH` 和 `PRE-SEND` 不属于当前仓库日志格式。若该脚本仍在使用，必须单独同步适配，不能把脚本修复当作主程序已修复。

本方案优先修复主程序。保留 **模式不符拒发** 的安全语义，不以绕过门禁作为修复。

## 2. 已知证据与待确认项

### 已确认

- `src/delegate/watchdog.rs:741` 调用模式门禁，模式不匹配时返回 `gate_mismatch`。
- `src/gemini_dom.rs:107` 默认模式选择器为 `gem-segmented-button button`、`button[aria-pressed]`。
- `src/gemini_dom.rs:336` 仅将按钮可见文本精确等于 `chat` / `task` 的控件视作模式按钮。
- `src/gemini_dom.rs:625` 点击定位复用相同的文本与选择器假设。
- `src/gemini_dom.rs:753` 已具备“检查 → CDP 鼠标点击 → DOM click 重试 → 复核”流程。
- 本机 CDP 页面的只读检查未发现当前默认选择器能识别的 Chat / Task 控件；现有会话显示 `ui_mode` 不可识别。
- 现有 `WrongModeChatNeon` 用例验证拒发，未验证 Chat 成功切到 Task。

### 实施前必须补齐的证据

1. 在专用 CDP Chrome 中打开一个**新的、未提交任务的** Gemini 会话；不要在用户正在使用的对话上试错。
2. 同时检查 `/app` 和 `/devmode`，记录规范化后的控件结构，不收集 Cookie、Token、完整聊天内容或 MCP 密钥。
3. 对 Chat / Task 控件记录：标签名、`role`、可见文本、`aria-label`、`aria-pressed`、`aria-selected`、`data-test-id`、稳定 class、祖先组件及可点击边界。
4. 确认模式切换是按钮、tab、menu、开关还是链接，以及切换后是否改变 URL。
5. 将实际 DOM 快照脱敏后保存为测试 fixture。没有实际结构前，不凭猜测批量添加 Google 内部 class 选择器。

## 3. 根因拆解

| 环节 | 当前实现 | 风险 |
| --- | --- | --- |
| 页面就绪 | `ui_mode` 未识别时，新会话最多等待约 5 秒便继续 | 尚未完成切换便进入门禁 |
| 控件发现 | 仅两类按钮选择器 | 新版控件不在候选集合内 |
| 模式识别 | 只认可见文本精确为 `chat` / `task` | 图标、aria-label、组合文本均无法识别 |
| 激活态识别 | `aria-pressed` 或父级 class 含 `selected` | `aria-selected`、组件自身状态等不被识别 |
| 点击 | 第一次 CDP 坐标点击，第二次 DOM click | 找不到目标时不会点击，只有两次短重试 |
| 退出 | 自动切换失败或发送前复核失败后拒发 | 这是正确的 fail-closed 行为，应保留 |
| 测试 | 已覆盖失败退出 | 缺少真实状态迁移和控件发现回归 |

旧版探测还依赖 `b.parentElement.className.includes("selected")`，容易受 DOM 层级变化影响。发现与识别逻辑分散在 `probe_page` 和 `locate_mode_button_point`，修复时必须共用，避免“探测认为已是 Task，但点击逻辑找不到 Task”的分裂状态。

## 4. 实施步骤

### 4.1 统一模式发现与状态识别

修改 `src/gemini_dom.rs`，新增内部 JS 模式发现 helper，供页面探测与点击定位共同调用。

- [ ] 按稳定优先级发现控件：`data-test-id` / 明确组件语义 → ARIA → 可见文本兼容回退。
- [ ] 支持实际页面使用的 `button`、`[role="button"]`、`[role="tab"]`、menu option 等控件类型。
- [ ] 标签匹配支持规范化后的 `innerText`、`aria-label` 和必要的稳定 data 属性。
- [ ] 优先识别控件自身的 `aria-pressed="true"`、`aria-selected="true"`、`aria-current` 或实际验证过的选中属性。
- [ ] 对 class 回退使用明确的 token / 组件边界，不采用无边界子串判断。
- [ ] 排除侧栏、历史消息、隐藏元素、禁用控件和反馈按钮。
- [ ] 同一模式有多个候选时，优先当前输入区附近的可见可操作控件，不盲点第一个全局匹配。
- [ ] 保留 `DomSelectors.mode_button` 覆盖机制，使紧急适配无需发版。

建议让 helper 一次返回结构化结果，而不是分散返回布尔值：

```js
{
  found: true,
  mode: "task",
  active: false,
  rect: { x: 0, y: 0, width: 0, height: 0 },
  discovery: "aria-label"
}
```

外部日志中的 `found` 只能表示找到目标；不能将“找到 Task 按钮”误当作“已经切到 Task”。

### 4.2 修复自动切换状态机

修改 `src/gemini_dom.rs` 的 `ensure_ui_mode`，必要时小幅调整 `src/delegate/watchdog.rs` 的就绪等待。

- [ ] 初始已处于目标模式时，直接返回，不产生额外点击。
- [ ] 找到目标后，先尝试 CDP 鼠标点击，再按实际状态轮询确认。
- [ ] CDP 点击后短暂等待 hydration / Angular 状态更新；确认失败再尝试 DOM click。
- [ ] 每轮重新发现控件，不跨 DOM 更新复用旧坐标。
- [ ] 若控件尚未挂载，在总就绪预算内有限重试；不能固定空等 5 秒后必然失败。
- [ ] 若点击触发导航，重新连接或复核当前正确 target，并确认输入框与回复基线仍有效。
- [ ] 保留现有发送前二次探测：只有 `probe.ui_mode == "task"` 才能发送。
- [ ] `--continue` 仍按当前约束处理；无法可靠验证时不根据陈旧 session 猜测通过。

重试只针对“找不到控件 / 控件未挂载 / 点击未生效”等可恢复情况。登录、验证码、Allow/Deny 卡片仍应立即转为既有人工介入流程，不得自动处理。

### 4.3 改善错误诊断，但不改变退出码契约

- [ ] 模式切换失败继续映射为 `EXIT_GATE_MISMATCH = 13`。
- [ ] 区分 `control_not_found`、`control_not_actionable`、`activation_unconfirmed` 等内部原因。
- [ ] 错误信息包含：请求模式、观察到的模式、页面 URL、尝试次数、控件发现来源及少量脱敏候选标签。
- [ ] 候选标签设置数量和长度上限；不输出整页 DOM、聊天正文、Cookie、URL 密钥或 MCP 参数。
- [ ] 找不到控件但页面显示需要登录 / 验证 / 审批时，保留现有更准确的错误分类。
- [ ] 可提供可选 debug 日志，但默认输出仍简洁，避免污染 JSON stdout；诊断写 stderr 或报告。

### 4.4 同步处理外部探测脚本

- [ ] 定位截图对应脚本，并固定其版本与调用入口。
- [ ] 移除“页面显示 Chat 便断言 DOM 切换完成”的错误假设。
- [ ] 脚本与主程序复用同一探测语义，或改为调用 `gemlatch task probe-cdp --cdp-port 9222` 获取标准状态。
- [ ] `/devmode` 与 `/app` 均验证；若任务模式只存在于其中一个入口，由实际验证决定唯一正确入口，而不是仅替换 URL 字符串。
- [ ] 不将临时的 `TASK_SWITCH` / `PRE-SEND` 日志格式替代正式报告与退出码。

## 5. 回归测试设计

### 5.1 单元 / DOM fixture 测试

在 `src/gemini_dom.rs` 测试或 `tests/gemini_probe_fixtures.js` 中增加真实结构的脱敏 fixture：

| 场景 | 预期 |
| --- | --- |
| 旧版 `aria-pressed` Chat / Task 按钮 | 保持兼容 |
| 新版实际控件，当前为 Chat | 找到 Task，`active=false` |
| 新版实际控件，当前为 Task | `ui_mode=task`，不点击 |
| 文本含图标、换行或额外空白 | 正确规范化识别 |
| 控件只有 `aria-selected` | 正确识别激活态 |
| 侧栏含 Task 文本、输入区无可操作控件 | 不误点、不误判 |
| 隐藏、禁用或不可点击目标 | 不视为成功 |
| 没有模式控件 | 明确返回未找到，最终仍拒发 |

同时测试“发现结果”和“点击后状态”，防止只验证 `found=true`。

### 5.2 CDP 集成测试

扩展 `tests/delegate_e2e.rs`，新增有状态 mock，不复用静态 `WrongModeChatNeon` 冒充成功场景。

1. 初始 probe 返回 `ui_mode=chat`。
2. Task 控件发现成功，记录 `Input.dispatchMouseEvent` 点击。
3. 点击后 mock 将状态改为 `task`。
4. 后续 probe 返回 `task`。
5. 断言 Task 切换发生在 `Input.insertText` 和发送按钮点击之前。
6. 使用最小测试任务走完整委派，断言报告 `ui_mode=task`、退出码 `0`。

至少覆盖：

- CDP 坐标点击成功。
- 第一次点击不生效，DOM click 回退成功。
- 控件延迟出现后切换成功。
- 点击导致 URL 变化时仍能正确复核。
- 始终停留在 Chat：退出 `13`，**远端 prompt 与任务文本均未插入、未发送**。
- 无法判断激活态：不能把目标按钮存在视为切换成功。

### 5.3 真实浏览器验收

真实验收是最低限度的人工确认步骤，测试 mock 不能替代。

```powershell
# 先记录只读基线，不提交任务
gemlatch task probe-cdp --cdp-port 9222

# 在专用 Chrome、新的测试会话中执行实际委派
gemlatch delegate --task-file <测试任务.md> `
  --mention <AppName> --ui-mode task --new-chat --format json
```

验收要求：

1. 从 Chat 开始，页面实际切到 Task，退出码为 `0`。
2. 报告中 `ui_mode=task`，并且只发送一份任务。
3. 已经是 Task 时不会重复点击或切换回 Chat。
4. 使用新版正式二进制验证，不是只运行源码 helper。
5. 如脚本作为产品入口，再重复一次脚本入口测试，确认 URL 和模式识别一致。

不要为验证而删除 `--ui-mode`、跳过发送前复核，或将 Chat 当作 Task 写入 session。

## 6. 验证命令与完成定义

实现后先运行最相关的测试，再执行完整门禁：

```powershell
cargo test --locked --test delegate_e2e delegate_enforces_task_mode
cargo test --locked gemini_dom
node tests/gemini_probe_fixtures.js
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --locked
```

若新增集成测试名称不同，将第一条替换为实际测试筛选条件。

修复完成需同时满足：

- [ ] 保存真实新控件的脱敏证据及 fixture。
- [ ] Chat → Task 的自动化状态迁移测试通过。
- [ ] 旧版控件 fixture 继续通过。
- [ ] 失败时仍退出 `13` 且绝不发送 prompt。
- [ ] 完整 Rust 测试、fmt、Clippy 和 JS fixtures 通过。
- [ ] 新版二进制在真实 Gemini Web 上完成一次成功切换与委派。
- [ ] `docs/delegate-guide.md` 更新模式控件兼容范围、诊断及自定义选择器示例。
- [ ] 若 v0.6.5 仍作为下一维护版本，将本项加入现有 `docs/internal/gemlatch-v0.6.5-plan.md` 的发现、实施顺序和发布验收；不修改其中无关审计项。

## 7. 建议改动范围与非目标

| 文件 | 改动 |
| --- | --- |
| `src/gemini_dom.rs` | 共用模式发现 helper、状态识别、切换重试与诊断 |
| `src/delegate/watchdog.rs` | 仅在必要时调整就绪等待和错误上下文 |
| `tests/delegate_e2e.rs` | 有状态 CDP mock 与发送顺序断言 |
| `tests/gemini_probe_fixtures.js` | 新版 / 旧版 DOM fixture |
| `docs/delegate-guide.md` | 使用与排障说明 |
| `docs/internal/gemlatch-v0.6.5-plan.md` | 纳入版本计划（若目标版本不变） |

本项**不做**：

- 不放宽 `--ui-mode task` 的校验。
- 不将 `ui_mode=None` 默认为 Task。
- 不用任意 URL 跳转代替可验证的控件切换。
- 不自动绕过登录、验证码或 Allow/Deny。
- 不在没有真实 DOM 证据时堆砌脆弱选择器。
- 不顺带重构无关的 CDP、model picker 或任务总线。

核心原则：**让自动切换真正生效；切换无法被证实时，继续安全拒发。**
