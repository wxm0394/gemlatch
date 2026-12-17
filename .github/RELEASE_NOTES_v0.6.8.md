# GemLatch v0.6.8

## 简体中文

本次更新重点修复多文件写入中断后的恢复、重复执行验收命令和委派报告状态不一致的问题。

- **补丁与回滚**　逐文件保存进度，重启后优先处理未完成的事务。遇到外部编辑时保留冲突文件。通过 `/health` 的 `snapshot_recovery.pending` 检查待处理项。只有 `restored` 表示已恢复指定快照，`blocked` 和 `compensated` 均返回错误。
- **任务与报告**　同一轮的重复完工请求复用验收结果。取消旧任务只影响该任务。较早的托管任务归档后仍可按 ID 查询，`wait` 会显示待答问题和报告副本错误。
- **网页与批处理**　发送前核对指定应用，减少重复发送。按任务项、命令行、清单默认值、环境变量、自动选择的顺序确定模型。批次遇限流时停止，返回退出码 `15` 和 `retry_after_sec`。
- **读取与审查**　分段读取同一文件时复用文本和索引。长行搜索显示命中位置。交叉审查覆盖已提交、已暂存和未跟踪的改动。

**升级自动化脚本**　`report_task_done` 的 `acceptance_attempt` 默认为 `1`。修复后再次验收时，把上次返回的 `next_acceptance_attempt` 填入 `acceptance_attempt`。只读模板 `recon` 和 `review` 使用描述性验收条件。`--max-stdout-bytes` 包含末尾换行，最小值为 40，`--detach` 模式为 112。详见[委派指南](https://github.com/DicSeek/gemlatch/blob/v0.6.8/docs/delegate-guide.md)。

## English

This release improves recovery after interrupted writes, prevents duplicate acceptance runs and keeps delegation reports consistent with the final task state.

- **Patch recovery** records progress before each file replacement and preserves conflicting external edits. Check `snapshot_recovery.pending` in `/health` after an interruption. Only `restored` confirms a successful restore. Both `blocked` and `compensated` return errors.
- **Tasks and reports** reuse the result of a repeated acceptance attempt and scope cancellation to the intended task. Older managed tasks remain available by ID. `wait` surfaces outstanding questions and report copy failures.
- **Web and batch delegation** verify the requested app before sending and reduce duplicate submissions. Model selection follows item, CLI, manifest defaults, environment, then automatic selection. A rate limit stops the batch with exit code `15` and `retry_after_sec`.
- **Reads and reviews** reuse file contents and line indexes within a request, show matches on long lines and account for committed, staged and untracked changes during cross-review.

**Upgrading scripts** — `report_task_done` defaults to `acceptance_attempt=1`. After fixing a failed check, pass the previous result’s `next_acceptance_attempt` as `acceptance_attempt`. Use descriptive criteria for the read-only `recon` and `review` templates. The minimum `--max-stdout-bytes` is 40 bytes including the newline, or 112 with `--detach`. See the [reference](https://github.com/DicSeek/gemlatch/blob/v0.6.8/docs/reference.md).
