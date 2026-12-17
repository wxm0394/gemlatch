# GemLatch v0.6.6

GemLatch v0.6.6 improves recovery after interrupted work, delivers complete isolated task results, and places explicit limits on transport and persisted data. It includes the Gemini Chat/Task switching fix already released in v0.6.5.

## English

- **Recovery artifacts preserve the actual work.** Isolated tasks save complete text and binary patches in protected local storage, verify hashes, and replay the patch against the recorded base to compare the resulting tree before cleanup. If export, verification, or storage limits prevent safe preservation, the worktree stays available. Reports expose `artifact_status`, `retained_worktree`, and `preservation_error`. Raw recovery patches may contain secrets; keep them private. Redacted previews are for inspection and do not replace the raw recovery copy.
- **Rollback can recover from interruption.** `rollback_last` checks all targets and backups before replacing files, keeps compensation copies, and records progress durably. An unfinished rollback blocks other writes and appears in `/health` and `gemlatch doctor`. Retry with the recorded snapshot ID to compensate the interrupted operation; call it again explicitly to perform the requested rollback. External edits that conflict with both recorded states block compensation rather than being overwritten. Historical snapshot manifests remain readable.
- **Delivery includes the whole task result.** Scoped squash delivery includes changes across multiple task commits and pending edits relative to the task base. The delivered commit represents the complete accepted result, with scope checks before delivery.
- **Task recovery respects running work.** Worker process identity, heartbeat, completed-tool progress, and acceptance progress are tracked separately. Long acceptance has its own bounded deadline. A live or uninspectable worker prevents cleanup; recovery failures remain visible and retry with bounded delays. Only one gateway can own a canonical workspace, including across ports, and isolated tasks protect both their original and active roots. Terminal reports remain available through `gemlatch wait` even when a worktree is retained. The local `POST /local/tasks/{id}/recover` endpoint retries preservation and cleanup after the worker and its calls have exited.
- **Resource limits fail visibly and preserve valid state.** HTTP bodies, CDP messages and queues, task stores, reports, and snapshots have enforced budgets. Oversized serialized records leave the previous valid record intact. Recovery storage admission limits reject new managed work without deleting referenced recovery data. Representative limits are 16 MiB for HTTP bodies and task/report records, 64 MiB per snapshot file, and 8 MiB per private recovery patch; larger patch exports retain the worktree. See the [resource policy](https://github.com/DicSeek/gemlatch/blob/v0.6.6/docs/reference.md#v066-recovery-and-resource-policy) for the full limits and retention rules.
- **Dependencies and release checks are maintained together.** This version updates `serde_json` for its advisory fix, replaces unmaintained `chrono` with Jiff while preserving existing timestamp formats, and updates withdrawn dependency versions. CI adds advisory/yank checks and isolated JSON crash regressions. Building from source requires Rust 1.96 or newer.
- **Release archives must pass native checks.** CI and release share quality gates for the same commit, including formatting, Clippy, Rust tests, JavaScript fixtures, HTTP/MCP smoke tests, and the minimum Rust version. Windows, Linux, and macOS release jobs extract the final archives and record native smoke results before checksums, provenance, and publication. A passing source build alone is insufficient to publish an archive.

Setup now emphasizes an **English (United States)** Google Account/Gemini interface as the main prerequisite for finding Developer Mode. Personal-account eligibility and enabled Gemini Apps Activity/History still apply; changing the language alone does not guarantee access. Default sandboxing and opt-in execution/delegation settings remain in place. (Availability reference: US region and age 18+ may affect access.)

**Manual acceptance:** Real delegation using the released binary in a fresh Gemini session remains to be confirmed manually. The inherited v0.6.5 mode gate still exits with code `13` without inserting the task prompt if the requested mode cannot be verified.

## 简体中文

GemLatch v0.6.6 改进任务中断后的恢复、隔离任务完整交付和资源容量控制，并继承已发布 v0.6.5 的 Gemini Chat/Task 自动切换修复。

- **恢复产物保留实际改动。** 隔离任务在受保护的本地目录保存完整文本与二进制补丁，校验哈希，并在记录的基线上重放、比较结果树后才清理工作树。导出、验证或容量限制导致无法安全保存时，工作树会保留，报告通过 `artifact_status`、`retained_worktree` 和 `preservation_error` 说明状态与位置。原始恢复补丁可能包含敏感内容，应保持私有；脱敏预览仅供检查，不能替代原始恢复副本。
- **回滚中断后可以恢复。** `rollback_last` 在替换前检查全部目标和备份，保存补偿副本并持久化进度。未完成的回滚会阻止其他写入，并显示在 `/health` 与 `gemlatch doctor` 中。使用记录的快照 ID 首次重试会补偿中断操作，再次显式调用才执行所请求的回滚。若外部修改与两种记录状态均不匹配，补偿会停止并报告冲突；历史快照清单仍可读取。
- **交付覆盖整个任务结果。** 交付提交包含任务基线以来的多次提交与尚未提交的改动，经过范围检查后合并为一个完整结果，避免只交付最后一次提交。
- **生命周期恢复尊重仍在运行的工作。** 独立追踪 worker 进程身份、心跳、工具完成进度与验收进度，长验收使用单独的有界期限。仍存活或无法确认状态的 worker 会阻止清理；恢复失败可诊断，并按有界延迟重试。跨端口网关也必须遵守同一工作区唯一所有权，隔离任务同时保护原工作区与活动工作树。工作树保留期间，仍可通过 `gemlatch wait` 读取终态报告；worker 与在途调用退出后，可通过本机 `POST /local/tasks/{id}/recover` 重试产物保存与清理。
- **资源超限明确报错并保留有效状态。** HTTP/CDP 传输与队列、任务记录、报告和快照都设置预算，超限序列化不会替换旧有效记录。恢复存储达到准入阈值时拒绝新增受管任务，不删除仍被引用的恢复数据。典型上限包括 HTTP 请求体及任务/报告记录各 16 MiB、快照单文件 64 MiB、私有恢复补丁 8 MiB；补丁超限会保留工作树。完整预算与保留规则见[资源策略](https://github.com/DicSeek/gemlatch/blob/v0.6.6/docs/reference.md#v066-recovery-and-resource-policy)。
- **依赖安全与构建要求同步更新。** 升级 `serde_json` 安全修复，使用保持历史时间戳格式兼容的 Jiff 替换停止维护的 `chrono`，更新已撤回的依赖版本，并加入安全公告、撤回状态检查与隔离 JSON 崩溃回归。源码构建要求 Rust 1.96 或更新版本。
- **三平台发行包须通过原生验证。** CI 与发行复用同提交的格式、Clippy、Rust 测试、JavaScript fixture、HTTP/MCP 冒烟和最低 Rust 版本门禁。Windows、Linux、macOS 的最终归档须解压并记录原生冒烟结果，之后才生成校验和、溯源证明并发布；仅源码构建通过不足以发布归档。

安装前提突出 Google 账号/Gemini 界面应设为 **English (United States)**，便于查找 Developer Mode。个人账号资格与 Gemini Apps Activity/History 要求仍然适用，语言设置本身不保证可用。默认沙箱及执行、委派功能的显式开启方式保持不变。（可用性参考：美国地区与年满 18 岁可能影响访问资格。）

**人工验收：** 正式二进制在新 Gemini 会话中的真实委派仍待人工确认。继承的 v0.6.5 模式门禁在无法确认目标模式时仍以退出码 `13` 拒绝插入任务文本。
