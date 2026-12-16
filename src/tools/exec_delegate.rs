use tokio_util::sync::CancellationToken;

use super::args::{GetPendingTaskArgs, ReportTaskDoneArgs, ScopedExecArgs, ShellExecArgs};
use super::helpers::{poisoned, problem};
use super::{AgentTools, ToolResult, ToolText};
use crate::redact::{PLACEHOLDER_PREFIX, TextKind, text_kind_for_command};
use crate::shell::Shell;
use crate::state::CommandRecord;
use crate::task_bus::{
    AcceptanceCommandResult, AcceptanceRecordInput, ReportStatus, ReportSubmission, TaskStatus,
    TaskTemplate, result_delimiters,
};

impl AgentTools {
    pub fn get_pending_task(&self, args: GetPendingTaskArgs) -> String {
        if !self.enable_delegate {
            return "[ERROR] delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true".to_owned();
        }
        self.json_response(self.get_pending_task_inner(args), Some(self.response_bytes))
    }

    pub(super) fn get_pending_task_inner(&self, args: GetPendingTaskArgs) -> ToolResult<String> {
        let bus = self
            .task_bus
            .as_ref()
            .ok_or_else(|| problem("delegate task bus is not enabled"))?;
        let Some(task) = bus.claim_pending_task(args.task_id.as_deref())? else {
            return Ok(serde_json::json!({
                "has_task": false,
                "message": "No pending delegated task."
            })
            .to_string());
        };
        let read_only = task.template.is_some_and(TaskTemplate::is_read_only);
        let mut template_instructions = task.template.map(|t| t.instructions().to_owned());
        if let (Some(instructions), Some(nonce)) = (&mut template_instructions, &task.nonce) {
            let (open, close) = result_delimiters(nonce);
            instructions.push_str(&format!(
                "\nWrap the structured result in your final assistant message with the exact delimiters below. Put each delimiter on its own line.\n{open}\n{close}"
            ));
        }
        let mut protocol_parts = vec![if read_only {
            "Use only read-only tools and return the result in your final assistant message."
                .to_owned()
        } else {
            "Explore with read-only tools first, batch edits into minimal safe_patch calls with verify, and call report_task_done when finished.".to_owned()
        }];
        if let Some(instr) = &template_instructions {
            protocol_parts.push(instr.clone());
        }
        let acceptance_gate_notice = if !read_only && !task.acceptance_commands.is_empty() {
            let notice = "ACCEPTANCE GATE: When you call report_task_done(status=\"completed\"), the gateway will automatically execute acceptance_commands on the server. If any command fails, the task remains Running and will be returned to you with failure details to fix.".to_owned();
            protocol_parts.push(notice.clone());
            Some(notice)
        } else {
            None
        };
        let mut payload = serde_json::json!({
            "has_task": true,
            "task_id": task.task_id,
            "mode": task.mode,
            "template": task.template,
            "template_instructions": template_instructions,
            "prompt": task.prompt,
            "constraints": task.constraints,
            "acceptance_criteria": task.acceptance_criteria,
            "acceptance_commands": task.acceptance_commands,
            "acceptance_cwd": task.acceptance_cwd,
            "acceptance_timeout_sec": task.acceptance_timeout_sec,
            "max_acceptance_retries": task.max_acceptance_retries,
            "acceptance_gate_notice": acceptance_gate_notice,
            "context_files": task.context_files,
            "allowed_write_globs": task.allowed_write_globs,
            "forbidden_paths": task.forbidden_paths,
            "isolation_branch": task.isolation_branch,
            "review_feedback": task.review_feedback,
            "base_head": task.base_head,
            "protocol_reminder": protocol_parts.join("\n")
        });
        if let Some(nonce) = task.nonce {
            payload["nonce"] = serde_json::Value::String(nonce);
        }
        let mut count = task.prompt_redactions;
        for field in [
            "prompt",
            "constraints",
            "acceptance_criteria",
            "acceptance_cwd",
            "context_files",
            "review_feedback",
        ] {
            count += self.redactor.redact_value(&mut payload[field]);
        }
        if let Some(commands) = payload["acceptance_commands"].as_array_mut() {
            for command in commands {
                if let Some(raw) = command.as_str() {
                    let (safe, hits) = self
                        .redactor
                        .redact_counted(text_kind_for_command(raw), raw);
                    *command = safe.into();
                    count += hits;
                }
            }
        }
        let mut inline = Vec::new();
        let mut remaining = self.response_bytes.min(8 * 1024) / 2;
        for file in task.context_files.iter().take(8) {
            if remaining == 0 || file.len() > 512 {
                break;
            }
            if let Ok(resolved) = self.resolve_read_path(file)
                && let Ok(text) = super::helpers::read_text(&resolved.path)
            {
                let (safe, hits) = self
                    .redactor
                    .redact_counted(crate::redact::text_kind_for_path(&resolved.path), &text);
                count += hits;
                let safe = crate::guard::truncate_utf8(&safe, remaining, "\n[context truncated]");
                remaining = remaining.saturating_sub(safe.len());
                inline.push(serde_json::json!({
                    "path": self.redactor.redact(TextKind::Source, &resolved.display_path),
                    "text": safe,
                }));
            }
        }
        if !inline.is_empty() {
            payload["context"] = inline.into();
        }
        if task.template == Some(crate::task_bus::TaskTemplate::Ops) {
            if let Some(ops_snapshot) = self.build_compact_ops_snapshot() {
                let (safe_ops, hits) = self
                    .redactor
                    .redact_counted(TextKind::Source, &ops_snapshot);
                count += hits;
                payload["ops_snapshot"] = safe_ops.into();
            }
        } else if let Some(repo_map) = self.build_compact_repo_map() {
            let (safe_map, hits) = self.redactor.redact_counted(TextKind::Source, &repo_map);
            count += hits;
            payload["repo_map"] = safe_map.into();
        }
        Ok(json_with_count(payload, count))
    }

    fn build_compact_repo_map(&self) -> Option<String> {
        if std::env::var("GEMLATCH_PRELOAD_REPO_MAP")
            .ok()
            .is_some_and(|v| v.trim() == "0" || v.trim().eq_ignore_ascii_case("false"))
        {
            return None;
        }
        let root = self.sandbox.root();
        let mut out = String::new();
        let mut builder = super::helpers::walk(root, &self.sandbox);
        builder.max_depth(Some(2));
        out.push_str("[TREE depth=2]\n");
        let mut entries = 0usize;
        for entry in builder.build().flatten() {
            if entry.depth() == 0 {
                continue;
            }
            if entries >= 60 || out.len() >= 1800 {
                out.push_str("... [tree folded]\n");
                break;
            }
            let is_dir = entry.file_type().is_some_and(|k| k.is_dir());
            out.push_str(&format!(
                "{}{}{}\n",
                "  ".repeat(entry.depth().saturating_sub(1)),
                entry.file_name().to_string_lossy(),
                if is_dir { "/" } else { "" }
            ));
            entries += 1;
        }
        if let Ok(status) = std::process::Command::new("git")
            .args(["status", "--short"])
            .current_dir(root)
            .output()
            && status.status.success()
        {
            let text = String::from_utf8_lossy(&status.stdout);
            let lines: Vec<&str> = text.lines().take(20).collect();
            if !lines.is_empty() {
                out.push_str("[GIT STATUS]\n");
                for line in lines {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        if let Ok(log) = std::process::Command::new("git")
            .args(["log", "-n", "5", "--oneline"])
            .current_dir(root)
            .output()
            && log.status.success()
        {
            let text = String::from_utf8_lossy(&log.stdout);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.push_str("[RECENT COMMITS]\n");
                out.push_str(trimmed);
                out.push('\n');
            }
        }
        if entries == 0 && out.len() <= 20 {
            return None;
        }
        Some(crate::guard::truncate_utf8(
            &out,
            3072,
            "\n[repo_map truncated]",
        ))
    }

    fn build_compact_ops_snapshot(&self) -> Option<String> {
        if std::env::var("GEMLATCH_PRELOAD_OPS_SNAPSHOT")
            .ok()
            .is_some_and(|v| v.trim() == "0" || v.trim().eq_ignore_ascii_case("false"))
        {
            return None;
        }
        let mut out = String::new();
        out.push_str(&format!(
            "[HOST] os={} arch={}\n",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
        let probes: &[(&str, &str, &[&str], usize)] = &[
            ("UPTIME", "uptime", &[], 2),
            ("DISK", "df", &["-h", "-x", "tmpfs", "-x", "devtmpfs"], 12),
            ("MEM", "free", &["-h"], 6),
            (
                "SYSTEMD_FAILED",
                "systemctl",
                &["--failed", "--no-pager", "--plain", "--no-legend"],
                12,
            ),
            (
                "DOCKER",
                "docker",
                &["ps", "-a", "--format", "{{.Names}}\t{{.Status}}"],
                15,
            ),
        ];
        for (label, prog, args, max_lines) in probes {
            if let Ok(output) = std::process::Command::new(prog).args(*args).output()
                && output.status.success()
            {
                let text = String::from_utf8_lossy(&output.stdout);
                let lines: Vec<&str> = text
                    .lines()
                    .map(str::trim_end)
                    .filter(|l| !l.trim().is_empty())
                    .take(*max_lines)
                    .collect();
                if !lines.is_empty() {
                    out.push_str(&format!("[{label}]\n"));
                    for line in lines {
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
        }
        Some(crate::guard::truncate_utf8(
            &out,
            2560,
            "\n[ops_snapshot truncated]",
        ))
    }

    pub async fn report_task_done(
        &self,
        args: ReportTaskDoneArgs,
        cancel: CancellationToken,
    ) -> String {
        if !self.enable_delegate {
            return "[ERROR] delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true".to_owned();
        }
        self.json_response(
            self.report_task_done_inner(args, cancel).await,
            Some(super::MUTATION_RESPONSE_BYTES),
        )
    }

    pub(super) async fn report_task_done_inner(
        &self,
        args: ReportTaskDoneArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let bus = self
            .task_bus
            .as_ref()
            .ok_or_else(|| problem("delegate task bus is not enabled"))?;
        let task = bus.get_task(&args.task_id)?.task;
        let mut redacted = 0;
        let mut sanitized = serde_json::json!({
            "summary": args.summary,
            "changed_files": args.changed_files,
            "verification": args.verification,
            "blockers": args.blockers,
            "questions": args.questions,
            "risk_points": args.risk_points,
        });
        redacted += self.redactor.redact_value(&mut sanitized);
        let args = ReportTaskDoneArgs {
            task_id: args.task_id,
            status: args.status,
            summary: serde_json::from_value(sanitized["summary"].take())?,
            changed_files: serde_json::from_value(sanitized["changed_files"].take())?,
            verification: serde_json::from_value(sanitized["verification"].take())?,
            blockers: serde_json::from_value(sanitized["blockers"].take())?,
            questions: serde_json::from_value(sanitized["questions"].take())?,
            risk_points: serde_json::from_value(sanitized["risk_points"].take())?,
        };
        if task.template.is_some_and(TaskTemplate::is_read_only) {
            return Err(problem(
                "Use the final response format from get_pending_task for this read-only task.",
            ));
        }
        if args.status == ReportStatus::Completed {
            if task.status == TaskStatus::Completed {
                return Ok(serde_json::json!({
                    "recorded": true,
                    "task_id": task.task_id,
                    "status": task.status,
                })
                .to_string());
            }
            if task.status.is_terminal() {
                return Err(problem(format!(
                    "task {} is already finalized with status {:?}",
                    task.task_id, task.status
                )));
            }
            if !task.acceptance_commands.is_empty() {
                let _operation = tokio::select! {
                    _ = cancel.cancelled() => return Err(problem("execution was cancelled")),
                    operation = self.mutation.lock() => operation,
                };
                self.check_mutation()?;
                let cwd = if let Some(ref dir) = task.acceptance_cwd {
                    Some(crate::shell::resolve_cwd_with_sandbox(
                        &self.sandbox,
                        Some(dir),
                    )?)
                } else {
                    None
                };
                let timeout_ms = task
                    .acceptance_timeout_sec
                    .clamp(1, 600)
                    .saturating_mul(1000);
                let gate_started = std::time::Instant::now();
                let mut results = Vec::with_capacity(task.acceptance_commands.len());
                for cmd in &task.acceptance_commands {
                    if cancel.is_cancelled() {
                        return Err(problem("execution was cancelled"));
                    }
                    let cmd_started = std::time::Instant::now();
                    if cmd.contains(PLACEHOLDER_PREFIX) {
                        return Err(problem(
                            "acceptance command contains a redaction placeholder; submit a new task using environment references",
                        ));
                    }
                    let kind = text_kind_for_command(cmd);
                    let mut res = if let Some(preset_spec) = cmd.strip_prefix("preset:") {
                        let mut parts = preset_spec.split_whitespace();
                        let preset_name = parts.next().unwrap_or("");
                        let preset_args: Vec<String> = parts.map(str::to_owned).collect();
                        if preset_name.is_empty() {
                            AcceptanceCommandResult {
                                command: cmd.clone(),
                                passed: false,
                                exit_code: None,
                                timed_out: false,
                                duration_ms: cmd_started.elapsed().as_millis() as u64,
                                output_tail: "empty preset name".to_owned(),
                            }
                        } else {
                            match self
                                .executor
                                .execute_with_override(
                                    preset_name,
                                    &preset_args,
                                    cwd.as_deref(),
                                    timeout_ms,
                                    cancel.clone(),
                                )
                                .await
                            {
                                Ok(exec_res) => AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: exec_res.passed(),
                                    exit_code: exec_res.exit_code,
                                    timed_out: exec_res.status == crate::exec::ExecStatus::TimedOut,
                                    duration_ms: exec_res.elapsed_ms as u64,
                                    output_tail: {
                                        redacted += exec_res.redacted;
                                        exec_res.output
                                    },
                                },
                                Err(err) => AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: false,
                                    exit_code: None,
                                    timed_out: false,
                                    duration_ms: cmd_started.elapsed().as_millis() as u64,
                                    output_tail: err.to_string(),
                                },
                            }
                        }
                    } else {
                        match crate::shell::execute_configured(
                            &self.sandbox,
                            cmd,
                            task.acceptance_cwd.as_deref(),
                            Shell::platform_default(),
                            (Some(timeout_ms), crate::shell::MAX_ACCEPTANCE_TIMEOUT_MS),
                            cancel.clone(),
                            self.cargo_target_dir.as_deref(),
                        )
                        .await
                        {
                            Ok(mut proc_res) => {
                                redacted += self.redactor.filter_process(kind, &mut proc_res);
                                let mut combined = String::new();
                                if !proc_res.stdout.is_empty() {
                                    combined.push_str(&proc_res.stdout);
                                }
                                if !proc_res.stderr.is_empty() {
                                    if !combined.is_empty() && !combined.ends_with('\n') {
                                        combined.push('\n');
                                    }
                                    combined.push_str(&proc_res.stderr);
                                }
                                AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: !proc_res.timed_out
                                        && !proc_res.cancelled
                                        && proc_res.exit_code == Some(0),
                                    exit_code: proc_res.exit_code,
                                    timed_out: proc_res.timed_out,
                                    duration_ms: proc_res.duration_ms,
                                    output_tail: combined,
                                }
                            }
                            Err(err) => AcceptanceCommandResult {
                                command: cmd.clone(),
                                passed: false,
                                exit_code: None,
                                timed_out: false,
                                duration_ms: cmd_started.elapsed().as_millis() as u64,
                                output_tail: err.to_string(),
                            },
                        }
                    };
                    let (command, hits) = self.redactor.redact_counted(kind, &res.command);
                    redacted += hits;
                    res.command = command;
                    let (output, hits) = self.redactor.redact_counted(kind, &res.output_tail);
                    redacted += hits;
                    res.output_tail = crate::compact::compact_command_output(&output, 4096).text;
                    results.push(res);
                }
                if cancel.is_cancelled() {
                    return Err(problem("execution was cancelled"));
                }
                let total_duration_ms = gate_started.elapsed().as_millis() as u64;
                if results.iter().all(|r| r.passed) {
                    let (symbols, hits) = self
                        .task_symbols(task.base_head.as_deref(), cancel.clone())
                        .await;
                    redacted += hits;
                    let record = bus.record_acceptance_pass_and_complete(
                        &args.task_id,
                        AcceptanceRecordInput {
                            total_duration_ms,
                            results,
                            summary: args.summary,
                            changed_files: args.changed_files,
                            verification: args.verification,
                            blockers: args.blockers,
                            questions: args.questions,
                            risk_points: args.risk_points,
                            symbol_summary: symbols,
                        },
                    )?;
                    return Ok(json_with_count(
                        serde_json::json!({
                            "recorded": true,
                            "task_id": record.task_id,
                            "status": record.status,
                            "acceptance_passed": true,
                            "acceptance_attempts": record.acceptance_attempts,
                            "isolation_branch": record.isolation_branch,
                            "symbol_summary": record.report.as_ref().and_then(|report| report.symbol_summary.as_ref()),
                        }),
                        redacted,
                    ));
                }
                let failure_details = results
                    .iter()
                    .filter(|r| !r.passed)
                    .map(|r| {
                        format!(
                            "- command: {}\n  exit_code: {:?}, timed_out: {}\n  output_tail:\n{}",
                            r.command, r.exit_code, r.timed_out, r.output_tail
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let (record, exhausted, attempt_num) = bus.record_acceptance_failure(
                    &args.task_id,
                    AcceptanceRecordInput {
                        total_duration_ms,
                        results,
                        summary: args.summary,
                        changed_files: args.changed_files,
                        verification: args.verification,
                        blockers: args.blockers,
                        questions: args.questions,
                        risk_points: args.risk_points,
                        symbol_summary: None,
                    },
                )?;
                let error = if exhausted {
                    format!(
                        "ACCEPTANCE GATE EXHAUSTED ({attempt_num}/{}):\n{failure_details}",
                        record.max_acceptance_retries
                    )
                } else {
                    format!(
                        "ACCEPTANCE GATE FAILED (attempt {attempt_num}/{}). Task is NOT completed yet (status remains Running). Please fix the failures below and call report_task_done(status=\"completed\") again:\n{failure_details}",
                        record.max_acceptance_retries
                    )
                };
                return Ok(json_with_count(
                    serde_json::json!({
                        "recorded": false, "task_id": record.task_id, "status": record.status, "error": error
                    }),
                    redacted,
                ));
            }
        }
        let symbols = if args.status == ReportStatus::Completed {
            let (symbols, hits) = self.task_symbols(task.base_head.as_deref(), cancel).await;
            redacted += hits;
            symbols
        } else {
            None
        };
        let record = bus.report_task_done(
            &args.task_id,
            ReportSubmission {
                status: args.status,
                summary: args.summary,
                changed_files: args.changed_files,
                verification: args.verification,
                blockers: args.blockers,
                questions: args.questions,
                risk_points: args.risk_points,
                acceptance_passed: None,
                symbol_summary: symbols,
            },
        )?;
        Ok(json_with_count(
            serde_json::json!({
                "recorded": true,
                "task_id": record.task_id,
                "status": record.status,
                "isolation_branch": record.isolation_branch,
                "symbol_summary": record.report.as_ref().and_then(|report| report.symbol_summary.as_ref()),
            }),
            redacted,
        ))
    }

    async fn task_symbols(
        &self,
        base: Option<&str>,
        cancel: CancellationToken,
    ) -> (Option<String>, usize) {
        let text = crate::git_diff::summarize_task(&self.sandbox, base, cancel).await;
        let (safe, redacted) = self.redactor.redact_counted(TextKind::Source, &text);
        let safe = crate::guard::truncate_utf8(&safe, 4096, "\n[symbol summary limited]");
        ((!safe.is_empty()).then_some(safe), redacted)
    }

    pub async fn scoped_exec(&self, args: ScopedExecArgs, cancel: CancellationToken) -> String {
        self.bounded_mutation_text(self.scoped_exec_inner(args, cancel).await)
            .text
    }

    pub(super) async fn scoped_exec_inner(
        &self,
        args: ScopedExecArgs,
        cancel: CancellationToken,
    ) -> ToolResult<ToolText> {
        let _operation = self.mutation.lock().await;
        self.check_mutation()?;
        // Validation failures are rejected calls, not a failed cargo check.
        self.executor
            .validate(&args.preset, args.args.as_deref().unwrap_or(&[]))?;
        let result = self
            .executor
            .execute(
                &args.preset,
                args.args.as_deref().unwrap_or(&[]),
                args.timeout_ms,
                cancel,
            )
            .await;
        let (passed, text, redacted) = match result {
            Ok(mut result) => {
                if args.compact.unwrap_or(true) {
                    let compacted = crate::compact::compact_command_output(
                        &result.output,
                        crate::compact::DEFAULT_COMPACT_MAX_BYTES,
                    );
                    if compacted.compacted {
                        result.output = compacted.text;
                    }
                }
                (result.passed(), result.render(), result.redacted)
            }
            Err(error) => {
                let (text, hits) = self
                    .redactor
                    .redact_counted(TextKind::Output, &format!("[execution error] {error}"));
                (false, text, hits)
            }
        };
        if args.preset == "cargo_check" {
            self.ledger
                .lock()
                .map_err(poisoned)?
                .record_check(passed, &text)?;
        }
        Ok(ToolText { text, redacted })
    }

    pub async fn shell_exec(&self, args: ShellExecArgs, cancel: CancellationToken) -> String {
        if !self.allow_shell_exec {
            return "[ERROR] shell_exec is disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true".to_owned();
        }
        self.json_response(self.shell_exec_inner(args, cancel).await, None)
    }

    pub(super) async fn shell_exec_inner(
        &self,
        args: ShellExecArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let _operation = tokio::select! {
            _ = cancel.cancelled() => return Err(problem("execution was cancelled before starting")),
            operation = self.mutation.lock() => operation,
        };
        self.check_mutation()?;
        let shell = args.shell.unwrap_or_else(Shell::platform_default);
        let shell_name = match shell {
            Shell::PowerShell => "powershell",
            Shell::Cmd => "cmd",
            Shell::Sh => "sh",
        };
        let mut result = crate::shell::execute_configured(
            &self.sandbox,
            &args.command,
            args.subpath.as_deref(),
            shell,
            (args.timeout_ms, crate::shell::MAX_TIMEOUT_MS),
            cancel,
            self.cargo_target_dir.as_deref(),
        )
        .await;
        let kind = text_kind_for_command(&args.command);
        let (command, mut hits) = self.redactor.redact_counted(kind, &args.command);
        if let Ok(result) = &mut result {
            hits += self.redactor.filter_process(kind, result);
        }
        let record = CommandRecord {
            command,
            subpath: self
                .redactor
                .redact(TextKind::Source, args.subpath.as_deref().unwrap_or(".")),
            shell: shell_name.into(),
            timestamp: String::new(),
            duration_ms: result.as_ref().map_or(0, |r| r.duration_ms),
            exit_code: result.as_ref().ok().and_then(|r| r.exit_code),
            timed_out: result.as_ref().is_ok_and(|r| r.timed_out),
            cancelled: result.as_ref().is_ok_and(|r| r.cancelled),
            error: result
                .as_ref()
                .err()
                .map(|error| self.redactor.redact(kind, &error.to_string())),
        };
        let ledger_error = self
            .ledger
            .lock()
            .map_err(poisoned)?
            .record_command(record)
            .err();
        let mut value = match result {
            Ok(mut result) => {
                let mut was_compacted = false;
                if args.compact.unwrap_or(false) {
                    let c_out = crate::compact::compact_command_output(
                        &result.stdout,
                        crate::compact::DEFAULT_COMPACT_MAX_BYTES,
                    );
                    if c_out.compacted {
                        result.stdout = c_out.text;
                        was_compacted = true;
                    }
                    let c_err = crate::compact::compact_command_output(
                        &result.stderr,
                        crate::compact::DEFAULT_COMPACT_MAX_BYTES,
                    );
                    if c_err.compacted {
                        result.stderr = c_err.text;
                        was_compacted = true;
                    }
                }
                let mut v = serde_json::to_value(result)?;
                if was_compacted {
                    v["compacted"] = serde_json::Value::Bool(true);
                }
                v
            }
            Err(error) => {
                let (error, count) = self.redactor.redact_counted(kind, &error.to_string());
                hits += count;
                serde_json::json!({"error": error})
            }
        };
        if let Some(error) = ledger_error {
            value["ledger_error"] = serde_json::Value::String(error.to_string());
        }
        Ok(json_with_count(value, hits))
    }

    fn json_response(&self, result: ToolResult<String>, limit: Option<usize>) -> String {
        let mut value = match result {
            Ok(text) if limit.is_none_or(|limit| text.len() <= limit) => return text,
            Ok(text) => {
                let parsed = serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default();
                let count = parsed["redacted_secrets"].as_u64().unwrap_or(0) as usize;
                let error = parsed["error"].as_str().unwrap_or(
                    "task response exceeds the configured budget; shorten the task or increase max_response_bytes",
                );
                return json_with_count(
                    serde_json::json!({
                        "error": crate::guard::truncate_utf8(error, limit.unwrap_or(1024) / 4, "…")
                    }),
                    count,
                );
            }
            Err(error) => serde_json::json!({"error": error.to_string()}),
        };
        let count = self.redactor.redact_value(&mut value);
        json_with_count(value, count)
    }
}

fn json_with_count(mut value: serde_json::Value, count: usize) -> String {
    if count > 0 {
        value["redacted_secrets"] = count.into();
    }
    value.to_string()
}
