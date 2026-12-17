# v0.6.6 实施与验收记录（原 v0.6.5 方案）

日期：2026-12-12（Asia/Shanghai）。基线为 `4af086a`，实施分支为 `codex/gemlatch-v065`。Task 模式修复沿用原工作区已提交的 `ef7bcde`，仅整合相关源码、测试及说明；原工作区不被覆盖。方案见 [v0.6.5 方案书](gemlatch-v0.6.5-plan.md)。

> 发布目标调整为 **v0.6.6**：v0.6.5 已由 `ef7bcde` 发布 Gemini Task 模式修复。本记录及方案文件名保留原始编号，GL-065 项目随 v0.6.6 交付，且包含既有 Task 修复。

## 实施范围

| 编号 | 已落地行为 | 永久回归与验证入口 |
| --- | --- | --- |
| GL-065-01 | serde_json >=1.0.157，保留 raw_value 覆盖；真实 MCP 输入受控处理 | `tests/json_advisory.rs`、`tests/http_smoke.py` |
| GL-065-02 | 私有原始二进制补丁、SHA256、独立 index 重放与树校验；导出/校验失败保留 worktree | `tests/isolation_v065.rs`、report 单元测试 |
| GL-065-03 | 全量预检、持久化补偿/进度日志、重启后重试、实际文件状态回执；待恢复事务阻止其他写入 | snapshot 单元测试、`tests/snapshot_v065.rs` |
| GL-065-04 | 基于 base 的完整 scoped squash delivery，覆盖多提交及未提交内容；交付引用保持可达 | `tests/isolation_v065.rs` |
| GL-065-05 | 进程启动身份、heartbeat、工具完成进度、独立 acceptance 期限；取消后等待退出；退避恢复、health/doctor 诊断、内核工作区锁 | managed recovery、watchdog 单元测试及 `tests/delegate_e2e.rs` |
| GL-065-06 | 同 SHA 可复用质量门禁；最终归档解压/MCP 冒烟与摘要凭证验证；Actions 固定 SHA；required checks 激活脚本 | `.github/workflows/quality.yml`、`release.yml`、`tests/release_receipts_test.py` |
| GL-065-07 | 有界 HTTP/CDP/任务/报告/快照读写，CDP 背压与取消清理，非破坏性保留策略；chrono 迁移 Jiff，sha2/其他 yank 依赖升级、持续审计 | budgets/local_http/cdp/task_bus/snapshot 测试、dependency policy |
| GL-065-08 | 语义模式控件发现、点击后验证，再插入任务；门禁不满足仍 exit 13 | 两组 Node fixtures、delegate 有状态 CDP mock |

## 实现选择与兼容性

- 原始恢复补丁限 8 MiB；超过上限保留工作树并明确报告。对外诊断补丁经过脱敏；完整原始产物仅供本地恢复，Windows 当前用户 ACL、Unix 0700/0600。Git 对象库仍属于受信任的本地存储边界。
- 成功交付建立独立 squash commit，并保留在 `refs/gemlatch/deliveries/<task_id>`；原有任务分支和提交历史不重写。恢复单位为 Git 文件树，不保存原暂存区划分、空目录或 Git 不跟踪的 ACL 元数据。子目录交付仅包含任务范围，原始恢复产物覆盖整个工作树改动。
- 历史 lease、任务记录、快照和报告继续可读；新增字段具有兼容默认值。Jiff 适配层保留已存 RFC3339 时间及 snapshot ID 格式。
- 执行 lease、heartbeat（30 秒）、进度停滞（900 秒）、acceptance（按命令预算，最多 3600+30 秒）分别判断。恢复单次预算 120 秒；无法确认 worker 退出则保留工作树，恢复重试最多间隔 300 秒。
- 工作区锁覆盖网关当前根和受管任务的原始/隔离根。内核锁覆盖规范化后的精确根路径，各实例需共享系统临时锁目录；祖先/子目录重叠根、不同用户/临时目录和网络文件系统不在此次验证范围。普通独立外部工具不参与此锁协议；unrestricted 模式的任意外部路径不构成全局文件系统互斥。
- 待恢复快照固定保留；恢复第一次重试优先完成之前的补偿，补偿完成后下一次明确调用才重新执行回滚。健康检查使用轻量日志摘要，详细回执才校验当前文件状态。
- 终态报告在清理完成后可见；明确保留 worktree 的终态可立即查询并显式重试恢复。报告/恢复原始产物不自动破坏性淘汰，4096 项或 1 GiB 时拒绝接收新受管任务。
- Windows 实际运行额外暴露了深层 async 栈问题，通过堆分配 HTTP 缓冲区和相关大 future 修复；跨审查和后台任务回归覆盖该路径。

## 本地验证证据

- `cargo test --locked`：完整 Windows 套件 301 项通过；精确各组结果见 `target/full-test-v065.log`（包括 isolated advisory 子进程）。
- `cargo fmt --all -- --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`：通过。
- `cargo +1.96.0 check --locked --workspace --all-targets`：通过，日志 `target/msrv-v065.log`。
- `node tests/gemini_probe_fixtures.js`：18 组 approval-card fixtures 与 full-reply fingerprint 通过；`node tests/gemini_mode_fixtures.js`：通过。
- `python tests/release_receipts_test.py`：9 项通过，包含错误SHA/tag/哈希/平台/缺失及非clean源码凭证拒绝，以及源状态采样。
- actionlint 1.7.12、Python 脚本语法检查：通过。依赖 audit/policy 无例外通过；独立无锁解析、all-target 构建及审计通过，日志 `target/fresh-resolution-validation.log`。
- Windows `cargo build --release --locked`：通过；最终 ZIP 解压后的隔离 HTTP/MCP、advisory输入和双模式烟测已通过。最终干净提交对应的归档与凭证写入 `target/release-validation/`；本地未提交源码的试验包凭证标记 `source_dirty=true`，不能用于发布。

本地日志位于忽略跟踪的 `target/`，不会把机器特有路径或临时恢复原始产物提交到仓库。

## 三平台 CI 跟踪

草稿 PR #14 首轮 CI `48955031065` 的 Ubuntu 全套测试与隔离 HTTP/MCP 冒烟、fmt/Clippy、MSRV、依赖审计和 JavaScript fixtures 均通过。macOS 发现工作区锁可能因并发子进程继承文件描述符而延迟释放，已增加显式内核 unlock 和 Unix 共享描述符回归；Windows 长 shell 测试保留 21 秒执行语义，将 25 秒命令期限增加到 60 秒以覆盖启动余量。随后修复 APFS 非 UTF-8 测试文件名假设。提交 `4d8f98f` 已在 [CI 48957612648](https://github.com/DicSeek/gemlatch/actions/runs/48957612648) 通过全部三平台测试、隔离 HTTP/MCP 冒烟及其他质量门禁。该证据属于版本调整前的实现基线；v0.6.6 发布准备提交须重新通过 PR 最新提交的 `required-quality`。

v0.6.6 发布准备提交 `7b4e392` 的 [CI 48964428985](https://github.com/DicSeek/gemlatch/actions/runs/48964428985) 通过 Linux/macOS 及其他质量检查，Windows 后台委派回归捕获租约删除与读取之间的竞争：文件元数据查询成功后，完成清理删除租约，随后打开文件返回 NotFound，使 `wait` 得到 HTTP 500。修复将打开阶段的 NotFound 视为记录已不存在，其他错误继续传播，并增加确定性删除回归。最终修复提交须重新通过三平台 CI；旧提交安装包不可作为修复后的发布凭证。

## 外部验收与发布条件

1. 本机为 Windows；Linux/macOS 行为由新增 CI 三平台测试和各平台最终归档冒烟验证。本地通过不代表远端 CI 已执行。
2. 依赖告警已启用，并在 2026-12-12 通过 GitHub HTTP 204 核验。主分支 required checks 尚未激活；新 workflow 到达 main 且该提交检查通过后，执行 `python scripts/configure_repository_checks.py --apply`。脚本拒绝使用旧提交成功记录激活门禁。
3. 已发布二进制在真实 Gemini `/devmode` 新会话的 Chat→Task 验收仍为发布后手动项；当前 DOM fixtures 与有状态 CDP mock 通过，不宣称在线端到端已验收。
4. 当前工作仅交付实现、测试和发布流程。未创建 v0.6.6 tag 或发布该版本 Release（既有 v0.6.5 保留）；SHA256SUMS 与 provenance 由发布流程在三平台凭证验证成功后生成。
5. 此次故障注入覆盖进程突然退出、损坏备份、替换/补偿失败、恢复重启、伪造进程身份、文件超限及导出失败；不宣称完成物理断电或全系统磁盘耗尽实验。
