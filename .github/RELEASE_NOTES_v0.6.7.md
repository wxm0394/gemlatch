# GemLatch v0.6.7

GemLatch v0.6.7 adds automatic and configurable reasoning selection for Gemini Web Task mode.

## English

- **Choose Task reasoning automatically.** When Task mode is selected without `--web-model` or `GEMLATCH_WEB_MODEL`, GemLatch estimates task complexity locally and chooses `Everyday help` (`Hydrogen`) for simpler requests or `Deeper analysis` (`Neon`) for tasks with stronger complexity signals. This heuristic does not call another model and may not match every task.
- **Set the level explicitly.** Use `--task-reasoning auto`, `--task-reasoning everyday`, or `--task-reasoning deep` with `gemlatch delegate`. Explicit levels override automatic selection and require Task mode. The option is available for `delegate-batch` as a default, and batch manifests may set `task_reasoning` in `defaults` or on individual tasks.
- **Verify before sending.** GemLatch checks the selected Task model before inserting the task prompt. If the requested mode or model cannot be confirmed in Gemini's current interface, delegation fails closed without sending the prompt.

Gemini's labels and model availability can change. Automatic selection is a local heuristic; choose `everyday` or `deep` when you need a specific level. Real delegation with the release binaries in a fresh Gemini session remains subject to manual acceptance.

## 简体中文

GemLatch v0.6.7 为 Gemini 网页端 Task 模式增加推理强度自动选择与手动配置。

- **按任务复杂度自动选择。** 选择 Task 模式且未指定 `--web-model`、也未配置 `GEMLATCH_WEB_MODEL` 时，GemLatch 在本地分析任务文本：简单请求倾向选择 `Everyday help`（`Hydrogen`），复杂任务倾向选择 `Deeper analysis`（`Neon`）。此判断不会额外调用模型，但启发式规则不一定适合所有任务。
- **手动指定推理强度。** `gemlatch delegate` 支持 `--task-reasoning auto`、`--task-reasoning everyday` 和 `--task-reasoning deep`。手动档位覆盖自动判断，并会自动要求 Task 模式。`delegate-batch` 支持命令行默认值；批处理清单也可在 `defaults` 或单个任务中设置 `task_reasoning`。
- **发送前验证。** 插入任务文本前，GemLatch 会检查 Task 模式及目标模型是否已选中。若无法在 Gemini 当前界面确认目标模式或模型，则拒绝发送任务文本。

Gemini 的菜单名称与模型可用性可能变化。自动选择是基于本地规则的估算；需要确定档位时请手动选择 `everyday` 或 `deep`。使用正式发行二进制在全新 Gemini 会话中的真实委派仍需人工验收。
