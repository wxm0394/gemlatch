use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf, absolute};

use clap::ValueEnum;
use tempfile::NamedTempFile;

use crate::sandbox::strip_verbatim_prefix;

const CLAUDE_START: &str = "<!-- GEMLATCH_DELEGATION_RULE:START -->";
const CLAUDE_END: &str = "<!-- GEMLATCH_DELEGATION_RULE:END -->";
const SKILL_DIR_NAME: &str = "gemlatch-delegation";
const DISPATCH_SCRIPT: &str = if cfg!(windows) {
    "dispatch-delegate.ps1"
} else {
    "dispatch-delegate.sh"
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum RuleAgent {
    Antigravity,
    Claude,
    Cursor,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum RuleLanguage {
    Zh,
    En,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum RuleScope {
    Global,
    Project,
}

/// `always_on` installs a rule that every conversation loads. `skill` installs an on-demand
/// `SKILL.md` that the agent only loads when the user explicitly asks for GemLatch delegation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum RuleMode {
    #[default]
    AlwaysOn,
    Skill,
}

#[derive(Debug)]
pub struct InstallRuleOptions {
    pub agent: RuleAgent,
    pub mention: String,
    pub lang: RuleLanguage,
    pub scope: Option<RuleScope>,
    pub mode: RuleMode,
    pub project_dir: Option<PathBuf>,
    pub dispatch_script: Option<PathBuf>,
    pub ui_mode: Option<String>,
    pub web_model: Option<String>,
    pub output: Option<PathBuf>,
    pub dry_run: bool,
    pub force: bool,
}

pub fn run_install_rule(opts: InstallRuleOptions) -> i32 {
    match install_rule(&opts, &mut io::stdout().lock()) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("gemlatch install-rule: {err}");
            1
        }
    }
}

fn install_rule(opts: &InstallRuleOptions, stdout: &mut impl Write) -> io::Result<()> {
    let target = resolve_target(opts)?;
    let script = match &opts.dispatch_script {
        Some(path) => absolute(path).map(strip_verbatim_prefix)?,
        None => {
            let exe = env::current_exe()?;
            let exe_dir = exe
                .parent()
                .ok_or_else(|| io::Error::other("executable has no parent directory"))?;
            let (path, found) = find_dispatch_script(exe_dir);
            if !found {
                eprintln!(
                    "gemlatch install-rule: warning: dispatch script was not found. Using {}. Pass --dispatch-script <path> to override.",
                    path.display()
                );
            }
            path
        }
    };
    guard_runtime_credentials(&target)?;
    guard_runtime_credentials(&script)?;
    let rule = render_rule(opts, &script)?;
    if opts.dry_run {
        write!(stdout, "Target: {}\n\n{rule}", target.display())
    } else {
        write_rule(&target, opts.agent, &rule, opts.force)
            .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", target.display())))?;
        writeln!(
            stdout,
            "Installed GemLatch delegation rule at {}",
            target.display()
        )
    }
}

fn resolve_target(opts: &InstallRuleOptions) -> io::Result<PathBuf> {
    if let Some(path) = &opts.output {
        return absolute(path);
    }

    let scope = opts.scope.unwrap_or(match opts.agent {
        RuleAgent::Cursor => RuleScope::Project,
        RuleAgent::Antigravity | RuleAgent::Claude => RuleScope::Global,
    });
    if opts.mode == RuleMode::Skill {
        return Ok(match scope {
            RuleScope::Global => match opts.agent {
                RuleAgent::Antigravity => home_dir()?
                    .join(".gemini")
                    .join("config")
                    .join("skills")
                    .join(SKILL_DIR_NAME)
                    .join("SKILL.md"),
                RuleAgent::Claude => home_dir()?
                    .join(".claude")
                    .join("skills")
                    .join(SKILL_DIR_NAME)
                    .join("SKILL.md"),
                // The shared Agent Skills directory also feeds generic agents.
                RuleAgent::Cursor => home_dir()?
                    .join(".agents")
                    .join("skills")
                    .join(SKILL_DIR_NAME)
                    .join("SKILL.md"),
            },
            RuleScope::Project => {
                let base = match &opts.project_dir {
                    Some(path) => absolute(path)?,
                    None => env::current_dir()?,
                };
                match opts.agent {
                    RuleAgent::Antigravity => base
                        .join(".agents")
                        .join("skills")
                        .join(SKILL_DIR_NAME)
                        .join("SKILL.md"),
                    RuleAgent::Claude => base
                        .join(".claude")
                        .join("skills")
                        .join(SKILL_DIR_NAME)
                        .join("SKILL.md"),
                    RuleAgent::Cursor => base
                        .join(".cursor")
                        .join("skills")
                        .join(SKILL_DIR_NAME)
                        .join("SKILL.md"),
                }
            }
        });
    }
    Ok(match scope {
        RuleScope::Global => match opts.agent {
            RuleAgent::Antigravity => home_dir()?
                .join(".gemini")
                .join("config")
                .join("rules")
                .join("gemlatch-delegation.md"),
            RuleAgent::Claude => home_dir()?.join(".claude").join("CLAUDE.md"),
            RuleAgent::Cursor => {
                return Err(io::Error::other(
                    "Cursor rules are project-scoped under .cursor/rules/. Use --scope project or pass --output <path>.",
                ));
            }
        },
        RuleScope::Project => {
            let base = match &opts.project_dir {
                Some(path) => absolute(path)?,
                None => env::current_dir()?,
            };
            match opts.agent {
                RuleAgent::Antigravity => base
                    .join(".agents")
                    .join("rules")
                    .join("gemlatch-delegation.md"),
                RuleAgent::Claude => base.join("CLAUDE.md"),
                RuleAgent::Cursor => base
                    .join(".cursor")
                    .join("rules")
                    .join("gemlatch-delegation.mdc"),
            }
        }
    })
}

fn home_dir() -> io::Result<PathBuf> {
    let vars = if cfg!(windows) {
        ["USERPROFILE", "HOME"]
    } else {
        ["HOME", "USERPROFILE"]
    };
    let home = vars
        .into_iter()
        .filter_map(env::var_os)
        .find(|value| !value.is_empty())
        .ok_or_else(|| {
            io::Error::other(
                "home directory unavailable. Set HOME or USERPROFILE, or pass --output <path>.",
            )
        })?;
    absolute(home)
}

fn find_dispatch_script(exe_dir: &Path) -> (PathBuf, bool) {
    let local = exe_dir.join("examples").join(DISPATCH_SCRIPT);
    if local.is_file() {
        return (strip_verbatim_prefix(local), true);
    }
    if matches!(
        exe_dir.file_name().and_then(|n| n.to_str()),
        Some("debug" | "release")
    ) && let Some(root) = exe_dir.ancestors().nth(2)
    {
        let in_source_tree = root.join("examples").join(DISPATCH_SCRIPT);
        if in_source_tree.is_file() {
            return (strip_verbatim_prefix(in_source_tree), true);
        }
    }
    (strip_verbatim_prefix(local), false)
}

fn guard_runtime_credentials(path: &Path) -> io::Result<()> {
    fn reserved(path: &Path) -> bool {
        path.parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(".runtime"))
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    ["secret.key", "current-mcp-url.txt"]
                        .iter()
                        .any(|reserved| name.eq_ignore_ascii_case(reserved))
                })
    }
    if reserved(path) || fs::canonicalize(path).is_ok_and(|path| reserved(&path)) {
        return Err(io::Error::other(
            "runtime credential files cannot be used as rule or dispatch script paths",
        ));
    }
    Ok(())
}

fn write_rule(target: &Path, agent: RuleAgent, rule: &str, force: bool) -> io::Result<()> {
    let existing = match fs::read(target) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let content = match (agent, existing.as_deref()) {
        (RuleAgent::Claude, Some(bytes)) => {
            let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
            merge_claude_rule(text, rule)?
        }
        (_, Some(bytes)) if bytes == rule.as_bytes() => return Ok(()),
        (_, Some(_)) if !force => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "an existing rule differs from the generated rule. Pass --force to overwrite it",
            ));
        }
        _ => rule.to_owned(),
    };
    if existing.as_deref() == Some(content.as_bytes()) {
        return Ok(());
    }

    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("rule path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(content.as_bytes())?;
    if existing.is_some() {
        temporary
            .as_file()
            .set_permissions(fs::metadata(target)?.permissions())?;
    }
    if existing.is_some() || (force && agent != RuleAgent::Claude) {
        temporary.persist(target)?;
    } else {
        temporary.persist_noclobber(target)?;
    }
    Ok(())
}

fn merge_claude_rule(existing: &str, rule: &str) -> io::Result<String> {
    let crlf = existing.contains("\r\n");
    let newline = if crlf { "\r\n" } else { "\n" };
    let rendered = if crlf {
        rule.replace('\n', "\r\n")
    } else {
        rule.to_owned()
    };
    let block = rendered.trim_end_matches(['\r', '\n']);
    let mut starts = existing.match_indices(CLAUDE_START);
    let mut ends = existing.match_indices(CLAUDE_END);
    match (starts.next(), ends.next()) {
        (Some((start, _)), Some((end, _)))
            if start < end && starts.next().is_none() && ends.next().is_none() =>
        {
            Ok(format!(
                "{}{block}{}",
                &existing[..start],
                &existing[end + CLAUDE_END.len()..]
            ))
        }
        (None, None) => {
            let mut combined = existing.to_owned();
            if !existing.is_empty() {
                if !existing.ends_with('\n') {
                    combined.push_str(newline);
                }
                if !existing.ends_with("\n\n") && !existing.ends_with("\n\r\n") {
                    combined.push_str(newline);
                }
            }
            combined.push_str(&rendered);
            Ok(combined)
        }
        _ => Err(io::Error::other(
            "Claude rule markers are incomplete, out of order, or repeated. Fix the markers before installing",
        )),
    }
}

fn unsafe_line_char(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}')
}

fn validate_arg<'a>(option: &str, value: &'a str) -> io::Result<&'a str> {
    if value.chars().any(|ch| {
        unsafe_line_char(ch)
            || matches!(
                ch,
                '\'' | '"' | '‘' | '’' | '‚' | '‛' | '“' | '”' | '„' | '‟'
            )
    }) {
        return Err(io::Error::other(format!(
            "{option} must not contain control characters, line breaks, or quotes"
        )));
    }
    let value = value.trim();
    if value.is_empty() {
        return Err(io::Error::other(format!("{option} must not be empty")));
    }
    Ok(value)
}

fn shell_literal(value: &str) -> String {
    let quoted = if cfg!(windows) {
        let mut escaped = String::new();
        for ch in value.chars() {
            escaped.push(ch);
            if matches!(ch, '\'' | '‘' | '’' | '‚' | '‛') {
                escaped.push(ch);
            }
        }
        escaped
    } else {
        value.replace('\'', "'\\''")
    };
    format!("'{quoted}'")
}

fn render_rule(opts: &InstallRuleOptions, script: &Path) -> io::Result<String> {
    let script = script
        .to_str()
        .filter(|s| !s.chars().any(unsafe_line_char))
        .ok_or_else(|| io::Error::other("--dispatch-script must be a single-line UTF-8 path"))?;
    let mention = validate_arg("--mention", &opts.mention)?;
    let mention = validate_arg("--mention", mention.strip_prefix('@').unwrap_or(mention))?;
    let script = shell_literal(script);
    let mention = shell_literal(mention);
    let (recon, acceptance, review, continuation, mut dispatch) = if cfg!(windows) {
        (
            "-Template recon",
            "-Acceptance",
            "-CrossReview",
            "-Mode continue",
            format!(
                "& {script} -TaskFile $taskFile -TargetDir (Get-Location).Path -Mode new -Template build -Acceptance 'preset:cargo_check' -Mention {mention} -AutoSwitchWorkspace"
            ),
        )
    } else {
        (
            "--template recon",
            "--acceptance",
            "--cross-review",
            "--mode continue",
            format!(
                "bash {script} --task-file \"$task_file\" --target-dir \"$PWD\" --mode new --template build --acceptance 'preset:cargo_check' --mention {mention} --auto-switch-workspace"
            ),
        )
    };
    for (option, ps_flag, value) in [
        ("--ui-mode", "-UiMode", opts.ui_mode.as_deref()),
        ("--web-model", "-WebModel", opts.web_model.as_deref()),
    ] {
        if let Some(value) = value {
            let flag = if cfg!(windows) { ps_flag } else { option };
            dispatch.push_str(&format!(
                " {flag} {}",
                shell_literal(validate_arg(option, value)?)
            ));
        }
    }

    let (description, task_text) = match opts.lang {
        RuleLanguage::Zh => (
            "将多步工程任务委派给 Gemini Web，并在本地验收。",
            "按侦察结果实施指定变更。写明范围、约束和验收标准。",
        ),
        RuleLanguage::En => (
            "Delegate multi-step engineering tasks to Gemini Web and verify them locally.",
            "Implement the scoped change from recon. State the scope, constraints, and acceptance criteria.",
        ),
    };
    let snippet = if cfg!(windows) {
        format!(
            r#"```powershell
$taskFile = [IO.Path]::GetTempFileName()
try {{
    $taskText = @'
{task_text}
'@
    [IO.File]::WriteAllText($taskFile, $taskText)
    {dispatch}
    $dispatchExit = $LASTEXITCODE
}} finally {{
    Remove-Item -LiteralPath $taskFile
}}
exit $dispatchExit
```"#
        )
    } else {
        format!(
            r#"```bash
(
  task_file=$(mktemp) || exit
  trap 'rm -f -- "$task_file"' EXIT
  cat >"$task_file" <<'GEMLATCH_TASK' || exit
{task_text}
GEMLATCH_TASK
  {dispatch}
)
```"#
        )
    };
    let body = match opts.lang {
        RuleLanguage::Zh => format!(
            r#"# GemLatch 委派规则

## 任务分流

- `<= 2` 次工具调用可完成的任务和需要亲自做出的架构判断，由主 Agent 直接处理。
- `>= 3` 次工具调用的代码勘察、多文件修改或构建测试，委派给 Gemini Web。

## 两阶段委派

1. 用 `{recon}` 做只读侦察（0 次 Allow 弹窗），记录文件、行号和边界条件。
2. 用 `build` 模板提交聚焦的实现任务，以 `{acceptance}` 指定网关执行的本地验收命令。把修改合并到尽量少的 `safe_patch` 调用中。

## 单轮派发

在一次终端调用中写入 UTF-8 任务文件并调用派发脚本。等待脚本返回紧凑 JSON，禁止轮询。替换示例的任务正文和验收命令。侦察阶段使用 `{recon}` 并省略 `{acceptance}`。

{snippet}

## 分层验收与两轮熔断

1. 先看 `<= 3 KiB` 的 JSON，重点检查 `status`、`exit_code`、`changed_files`、`acceptance_passed`、`acceptance_summary`、`risk_points` 和 `review`。按需读取 `report_path` 中的完整报告。
2. 高风险变更启用 `{review}`，让第二个只读会话检查差异。
3. 同一子任务最多返工 2 轮。用 `{continuation}` 复用会话。第二轮仍未通过验收时停止委派，由主 Agent 接管收尾。

## 退出码与人工授权

| 退出码 | 状态 | 处理方式 |
| --- | --- | --- |
| `0` | `completed` | 进入分层验收 |
| `1` | `local_error` | 检查参数和本地前置条件 |
| `2` | `failed` | 查看 `summary`、`blockers` 和验收结果 |
| `3` | `needs_input` | 提请用户澄清或在当前会话补充条件 |
| `4` | `needs_human` | 请用户处理登录、验证码或 Allow/Deny 卡片 |
| `5` | `timed_out` | 缩小任务范围或调整超时 |
| `6` | `cancelled` | 确认任务已取消 |
| `7` | `completed_unreported` | 查看 `web_reply_excerpt` 并在当前会话追问 |
| **`10`** | **`gateway_unreachable`** | **立即停止（STOP），请用户启动启用委派的网关。禁止静默回退到主 Agent 并消耗其配额执行大型任务。** |
| `11` | `workspace_conflict` / `outside_gateway_root` | 检查网关工作区和运行中的任务 |
| `12` | `cdp_unavailable` | 检查 Chrome 调试端口和登录状态 |
| `13` | `gate_mismatch` | 核对 Gemini Web 界面模式和模型 |
| `14` | `review_rejected` | 根据审查意见返工 |
| `15` | `rate_limited` | 按 `retry_after_sec` 等待模型冷却后再试 |

禁止绕过 Allow/Deny 卡片或自动点击 Allow。登录、验证码及授权决定由用户本人处理。禁止打印 `secret.key` 或 `current-mcp-url.txt` 的内容。
"#
        ),
        RuleLanguage::En => format!(
            r#"# GemLatch delegation rule

## Turn threshold

- Handle tasks needing `<= 2` tool calls and first-hand architectural judgments directly.
- Delegate tasks needing `>= 3` tool calls, such as broad code reconnaissance, multi-file edits, or build and test work, to Gemini Web.

## Two-phase funnel

1. Run `{recon}` for read-only reconnaissance (0 Allow popups). Capture paths, line numbers, and edge cases.
2. Use the `build` template for the scoped implementation and `{acceptance}` for commands the gateway runs locally. Batch edits into as few `safe_patch` calls as practical.

## Single-turn dispatch

Write the UTF-8 task file and run the dispatch script in one terminal call. Wait for its compact JSON result without polling. Replace the example task text and acceptance command. For recon, use `{recon}` and omit `{acceptance}`.

{snippet}

## Layered verification and 2-round circuit breaker

1. Read the `<= 3 KiB` JSON first. Check `status`, `exit_code`, `changed_files`, `acceptance_passed`, `acceptance_summary`, `risk_points`, and `review`. Open the full report at `report_path` on demand.
2. Use `{review}` on high-risk changes so a second read-only session checks the diff.
3. Cap rework at 2 rounds per subtask. Reuse the chat with `{continuation}`. If the second round still fails acceptance, stop delegating and finish locally.

## Exit codes and human approval

| Exit code | Status | Action |
| --- | --- | --- |
| `0` | `completed` | Proceed to layered verification |
| `1` | `local_error` | Check arguments and local preflight |
| `2` | `failed` | Inspect `summary`, `blockers`, and acceptance results |
| `3` | `needs_input` | Ask the user or clarify in the active chat |
| `4` | `needs_human` | Ask the user to handle sign-in, CAPTCHA, or an Allow/Deny card |
| `5` | `timed_out` | Narrow the task or adjust the timeout |
| `6` | `cancelled` | Confirm the cancellation |
| `7` | `completed_unreported` | Inspect `web_reply_excerpt` and follow up in the active chat |
| **`10`** | **`gateway_unreachable`** | **STOP and ask the user to start the gateway with delegation enabled. Never silently fall back to spending host quota on a large task.** |
| `11` | `workspace_conflict` / `outside_gateway_root` | Check the gateway workspace and active tasks |
| `12` | `cdp_unavailable` | Check the Chrome debugging port and sign-in state |
| `13` | `gate_mismatch` | Check Gemini Web's UI mode and model |
| `14` | `review_rejected` | Rework based on review findings |
| `15` | `rate_limited` | Wait for the model cooldown indicated by `retry_after_sec` |

Never bypass Allow/Deny cards or auto-click Allow. The user handles sign-in, CAPTCHA, and approval decisions. Never print the contents of `secret.key` or `current-mcp-url.txt`.
"#
        ),
    };
    if opts.mode == RuleMode::Skill {
        let (name, trigger) = match opts.lang {
            RuleLanguage::Zh => (
                "gemlatch-delegation",
                "仅当用户明确要求使用 GemLatch 或委派给 Gemini Web 时（例如“用 gemlatch”“委派给 gemini”“让 Gemini 处理”），才加载并执行本技能；平时不要自动触发，也不要在网关未启动时主动尝试委派。",
            ),
            RuleLanguage::En => (
                "gemlatch-delegation",
                "Use only when the user explicitly asks for GemLatch or delegation to Gemini Web (for example \"use gemlatch\", \"delegate to gemini\", or \"let Gemini handle this\"). Do not trigger automatically during normal work, and do not attempt delegation when the gateway is not running.",
            ),
        };
        let heading = match opts.lang {
            RuleLanguage::Zh => "# GemLatch 委派技能",
            RuleLanguage::En => "# GemLatch delegation skill",
        };
        return Ok(format!(
            "---\nname: {name}\ndescription: \"{trigger}\"\n---\n{heading}\n\n{body}"
        ));
    }
    Ok(match opts.agent {
        RuleAgent::Antigravity => {
            format!("---\ntrigger: always_on\ndescription: \"{description}\"\n---\n{body}")
        }
        RuleAgent::Claude => format!("{CLAUDE_START}\n{body}{CLAUDE_END}\n"),
        RuleAgent::Cursor => {
            format!("---\ndescription: \"{description}\"\nalwaysApply: true\n---\n{body}")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn options(agent: RuleAgent, dir: &Path) -> InstallRuleOptions {
        InstallRuleOptions {
            agent,
            mention: "gemlatch".into(),
            lang: RuleLanguage::Zh,
            scope: None,
            mode: RuleMode::AlwaysOn,
            project_dir: Some(dir.into()),
            dispatch_script: Some(dir.join("path with spaces").join(DISPATCH_SCRIPT)),
            ui_mode: None,
            web_model: None,
            output: None,
            dry_run: false,
            force: false,
        }
    }

    #[test]
    fn renders_each_agent_in_both_languages_with_native_dispatch_flags() {
        let dir = tempdir().unwrap();
        for agent in [RuleAgent::Antigravity, RuleAgent::Claude, RuleAgent::Cursor] {
            for (lang, heading) in [
                (RuleLanguage::Zh, "# GemLatch 委派规则"),
                (RuleLanguage::En, "# GemLatch delegation rule"),
            ] {
                let mut opts = options(agent, dir.path());
                opts.lang = lang;
                opts.mention = " @MY ".into();
                opts.ui_mode = Some("task".into());
                opts.web_model = Some("Pro,Thinking".into());
                let script = opts.dispatch_script.as_deref().unwrap();
                let rule = render_rule(&opts, script).unwrap();

                match agent {
                    RuleAgent::Antigravity => {
                        assert!(rule.starts_with("---\ntrigger: always_on\ndescription: \""));
                        assert!(!rule.contains("alwaysApply:"));
                    }
                    RuleAgent::Claude => {
                        assert!(rule.starts_with(&format!("{CLAUDE_START}\n{heading}")));
                        assert!(rule.ends_with(&format!("{CLAUDE_END}\n")));
                        assert!(!rule.contains("\n---\n"));
                    }
                    RuleAgent::Cursor => {
                        assert!(rule.starts_with("---\ndescription: \""));
                        assert!(rule.contains("\nalwaysApply: true\n---\n"));
                        assert!(!rule.contains("trigger:"));
                    }
                }
                let [
                    task_file,
                    mention,
                    auto_switch_workspace,
                    ui_mode,
                    web_model,
                    cross_review,
                    acceptance,
                ] = if cfg!(windows) {
                    [
                        "-TaskFile",
                        "-Mention",
                        "-AutoSwitchWorkspace",
                        "-UiMode",
                        "-WebModel",
                        "-CrossReview",
                        "-Acceptance",
                    ]
                } else {
                    [
                        "--task-file",
                        "--mention",
                        "--auto-switch-workspace",
                        "--ui-mode",
                        "--web-model",
                        "--cross-review",
                        "--acceptance",
                    ]
                };
                for expected in [
                    heading,
                    &shell_literal(script.to_str().unwrap()),
                    &format!(
                        "{mention} 'MY' {auto_switch_workspace} {ui_mode} 'task' {web_model} 'Pro,Thinking'"
                    ),
                    task_file,
                    cross_review,
                    acceptance,
                    "`<= 2`",
                    "`>= 3`",
                    "`<= 3 KiB`",
                    "`report_path`",
                    "**`10`**",
                    "`gateway_unreachable`",
                    "| `15` | `rate_limited` |",
                    "STOP",
                    "Allow/Deny",
                    "`secret.key`",
                    "`current-mcp-url.txt`",
                ] {
                    assert!(rule.contains(expected), "missing {expected}");
                }
                assert!(!rule.contains("@MY"));
            }
        }
    }

    #[test]
    fn validates_snippet_arguments_before_writing() {
        let dir = tempdir().unwrap();
        let mut opts = options(RuleAgent::Cursor, dir.path());
        opts.mention = "@".into();
        let err = install_rule(&opts, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("--mention"));
        for bad in [
            "a\nb",
            "a\rb",
            "a\tb",
            "a\u{007f}b",
            "a'b",
            "a\"b",
            "a’b",
            "a\u{2028}b",
        ] {
            for option in ["--mention", "--ui-mode", "--web-model"] {
                let mut opts = options(RuleAgent::Cursor, dir.path());
                match option {
                    "--mention" => opts.mention = bad.into(),
                    "--ui-mode" => opts.ui_mode = Some(bad.into()),
                    _ => opts.web_model = Some(bad.into()),
                }
                let err = install_rule(&opts, &mut Vec::new()).unwrap_err();
                assert!(err.to_string().contains(option));
            }
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn resolves_global_destinations_with_native_separators() {
        let dir = tempdir().unwrap();
        let home = home_dir().unwrap();
        for (agent, expected) in [
            (
                RuleAgent::Antigravity,
                home.join(".gemini")
                    .join("config")
                    .join("rules")
                    .join("gemlatch-delegation.md"),
            ),
            (RuleAgent::Claude, home.join(".claude").join("CLAUDE.md")),
        ] {
            let opts = options(agent, dir.path());
            assert_eq!(
                resolve_target(&opts).unwrap().as_os_str(),
                expected.as_os_str()
            );
        }
    }

    #[test]
    fn resolves_project_destinations_and_cursor_override() {
        let dir = tempdir().unwrap();
        for (agent, expected) in [
            (
                RuleAgent::Antigravity,
                dir.path()
                    .join(".agents")
                    .join("rules")
                    .join("gemlatch-delegation.md"),
            ),
            (RuleAgent::Claude, dir.path().join("CLAUDE.md")),
            (
                RuleAgent::Cursor,
                dir.path()
                    .join(".cursor")
                    .join("rules")
                    .join("gemlatch-delegation.mdc"),
            ),
        ] {
            let mut opts = options(agent, dir.path());
            if agent != RuleAgent::Cursor {
                opts.scope = Some(RuleScope::Project);
            }
            assert_eq!(
                resolve_target(&opts).unwrap().as_os_str(),
                expected.as_os_str()
            );
        }
        let mut opts = options(RuleAgent::Cursor, dir.path());
        opts.scope = Some(RuleScope::Global);
        let err = install_rule(&opts, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains(".cursor/rules/"));
        assert!(err.to_string().contains("--output"));
        let override_path = dir.path().join("override.mdc");
        opts.output = Some(override_path.clone());
        assert_eq!(resolve_target(&opts).unwrap(), override_path);
    }

    #[test]
    fn skill_mode_writes_skill_md_with_on_demand_frontmatter() {
        let dir = tempdir().unwrap();
        let home = home_dir().unwrap();
        for (agent, expected) in [
            (
                RuleAgent::Antigravity,
                home.join(".gemini")
                    .join("config")
                    .join("skills")
                    .join("gemlatch-delegation")
                    .join("SKILL.md"),
            ),
            (
                RuleAgent::Claude,
                home.join(".claude")
                    .join("skills")
                    .join("gemlatch-delegation")
                    .join("SKILL.md"),
            ),
            (
                RuleAgent::Cursor,
                dir.path()
                    .join(".cursor")
                    .join("skills")
                    .join("gemlatch-delegation")
                    .join("SKILL.md"),
            ),
        ] {
            let mut opts = options(agent, dir.path());
            opts.mode = RuleMode::Skill;
            assert_eq!(
                resolve_target(&opts).unwrap().as_os_str(),
                expected.as_os_str()
            );
        }
        let mut opts = options(RuleAgent::Claude, dir.path());
        opts.mode = RuleMode::Skill;
        opts.scope = Some(RuleScope::Project);
        assert_eq!(
            resolve_target(&opts).unwrap(),
            dir.path()
                .join(".claude")
                .join("skills")
                .join("gemlatch-delegation")
                .join("SKILL.md")
        );
        let rule = render_rule(&opts, &dir.path().join("dispatch-delegate.ps1")).unwrap();
        assert!(rule.starts_with("---\nname: gemlatch-delegation\ndescription: \""));
        assert!(rule.contains("不要自动触发"));
        assert!(!rule.contains("trigger: always_on"));
        assert!(!rule.contains("alwaysApply: true"));
        opts.lang = RuleLanguage::En;
        let rule = render_rule(&opts, &dir.path().join("dispatch-delegate.ps1")).unwrap();
        assert!(rule.contains("Do not trigger automatically"));
    }

    #[test]
    fn dispatch_discovery_orders_portable_source_tree_and_fallback_paths() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("examples").join(DISPATCH_SCRIPT);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "").unwrap();
        for profile in ["debug", "release"] {
            let exe_dir = dir.path().join("target").join(profile);
            let portable = exe_dir.join("examples").join(DISPATCH_SCRIPT);
            assert_eq!(find_dispatch_script(&exe_dir), (source.clone(), true));
            fs::create_dir_all(portable.parent().unwrap()).unwrap();
            fs::write(&portable, "").unwrap();
            assert_eq!(find_dispatch_script(&exe_dir), (portable, true));
        }
        let exe_dir = dir.path().join("bin");
        assert_eq!(
            find_dispatch_script(&exe_dir),
            (exe_dir.join("examples").join(DISPATCH_SCRIPT), false)
        );
    }

    #[test]
    fn claude_appends_idempotently_and_updates_only_its_block() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let mut opts = options(RuleAgent::Claude, dir.path());
        opts.output = Some(path.clone());
        let prefix = "# User instructions\r\n\r\nKeep these trailing spaces.  ";
        fs::write(&path, prefix).unwrap();

        install_rule(&opts, &mut Vec::new()).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        assert!(first.starts_with(&format!("{prefix}\r\n\r\n{CLAUDE_START}\r\n")));
        assert!(first.ends_with(&format!("{CLAUDE_END}\r\n")));
        install_rule(&opts, &mut Vec::new()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), first);

        let suffix = "\r\n# More user instructions\n";
        fs::write(&path, format!("{first}{suffix}")).unwrap();
        opts.lang = RuleLanguage::En;
        install_rule(&opts, &mut Vec::new()).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.starts_with(&format!(
            "{prefix}\r\n\r\n{CLAUDE_START}\r\n# GemLatch delegation rule\r\n"
        )));
        assert!(updated.ends_with(&format!("{CLAUDE_END}\r\n{suffix}")));
        assert_eq!(updated.matches(CLAUDE_START).count(), 1);
        assert_eq!(updated.matches(CLAUDE_END).count(), 1);
    }

    #[test]
    fn claude_preserves_unpaired_reversed_and_repeated_markers() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let mut opts = options(RuleAgent::Claude, dir.path());
        opts.output = Some(path.clone());
        opts.force = true;
        for text in [
            CLAUDE_START.to_owned(),
            CLAUDE_END.to_owned(),
            format!("{CLAUDE_END}\nuser text\n{CLAUDE_START}"),
            format!("{CLAUDE_START}\n{CLAUDE_START}\n{CLAUDE_END}"),
        ] {
            fs::write(&path, &text).unwrap();
            assert!(
                install_rule(&opts, &mut Vec::new())
                    .unwrap_err()
                    .to_string()
                    .contains("markers")
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn standalone_rules_require_force_for_different_existing_content() {
        let dir = tempdir().unwrap();
        for agent in [RuleAgent::Antigravity, RuleAgent::Cursor] {
            let mut opts = options(agent, dir.path());
            let path = dir.path().join(format!("{agent:?}.md"));
            opts.output = Some(path.clone());
            fs::write(&path, "editor's rule\n").unwrap();

            let err = install_rule(&opts, &mut Vec::new()).unwrap_err();
            assert!(err.to_string().contains("--force"));
            assert_eq!(fs::read_to_string(&path).unwrap(), "editor's rule\n");

            opts.force = true;
            install_rule(&opts, &mut Vec::new()).unwrap();
            let expected = render_rule(&opts, opts.dispatch_script.as_deref().unwrap()).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
            opts.force = false;
            install_rule(&opts, &mut Vec::new()).unwrap();
        }
    }

    #[test]
    fn dry_run_prints_target_and_rule_without_creating_parent() {
        let dir = tempdir().unwrap();
        let mut opts = options(RuleAgent::Cursor, dir.path());
        opts.dry_run = true;
        let mut output = Vec::new();
        install_rule(&opts, &mut output).unwrap();
        let target = resolve_target(&opts).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.starts_with(&format!("Target: {}\n\n---\n", target.display())));
        assert!(output.contains("alwaysApply: true"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
