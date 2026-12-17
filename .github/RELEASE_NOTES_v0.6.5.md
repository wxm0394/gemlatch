## Gemini Task mode auto-switch fix

GemLatch now finds Gemini's visible Chat and Task controls through their text and accessibility attributes, then checks the selected state after switching. This restores `--ui-mode task` on the current Gemini `/devmode` interface while keeping the send gate fail-closed: if Task cannot be verified, GemLatch exits with code `13` without sending the prompt.

The release includes a sanitized fixture from a fresh Gemini `/devmode` page, a stateful CDP regression that verifies switching happens before prompt insertion, and updated selector troubleshooting in the delegation guide.

Automated Rust tests, Clippy, formatting, and both JavaScript DOM fixture suites pass. A real delegation with the released binary in a fresh Gemini session remains to be confirmed manually.

## Gemini Task 模式自动切换修复

GemLatch 现在会根据可见文本和无障碍属性查找 Gemini 的 Chat/Task 控件，并在切换后复核选中状态，修复当前 `/devmode` 页面下 `--ui-mode task` 无法自动切换的问题。如果无法确认 Task 模式，仍以退出码 `13` 拒绝发送任务文本。

本版本加入了新建 `/devmode` 页面脱敏快照、有状态 CDP 回归（确认切换发生在插入任务文本之前），并更新了委派指南和选择器排障说明。

Rust 测试、Clippy、格式检查及两组 JavaScript DOM fixture 均通过。使用正式发布二进制在新 Gemini 会话中的真实委派仍待人工确认。
