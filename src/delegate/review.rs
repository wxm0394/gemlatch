use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::guard::truncate_utf8;
use crate::task_bus::TaskTemplate;

use super::DelegateOptions;
use super::report::DelegateReport;
use super::watchdog::execute_delegate_internal;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CrossReviewSummary {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    #[serde(default)]
    pub blocker_count: usize,
    #[serde(default)]
    pub warning_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_report_path: Option<String>,
}

fn contains_unnegated_verdict_keyword(upper: &str, keyword: &str) -> bool {
    let bytes = upper.as_bytes();
    let mut search_from = 0;
    while let Some(rel_idx) = upper[search_from..].find(keyword) {
        let start = search_from + rel_idx;
        let end = start + keyword.len();
        search_from = end;

        let prev_ok = upper[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        let next_ok = upper[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        if !prev_ok || !next_ok {
            continue;
        }

        let line_start = bytes[..start]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |idx| idx + 1);
        let prefix = upper[line_start..start].trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '*' | '`' | '"' | '\'' | '(' | '[')
        });
        let prev_word = prefix
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
            .rfind(|w| !w.is_empty());
        if matches!(
            prev_word,
            Some(
                "NO" | "NOT"
                    | "CANNOT"
                    | "CAN'T"
                    | "CANT"
                    | "DON'T"
                    | "DONT"
                    | "DOESN'T"
                    | "DOESNT"
                    | "DIDN'T"
                    | "DIDNT"
                    | "WON'T"
                    | "WONT"
                    | "NEVER"
                    | "WITHOUT"
                    | "NEITHER"
                    | "NOR"
                    | "NONE"
            )
        ) {
            continue;
        }
        return true;
    }
    false
}

fn strip_finding_prefix(line: &str) -> &str {
    let mut s = line.trim();
    loop {
        let before = s;
        s = s.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, '-' | '*' | '+' | '>' | '#' | '`' | '•')
        });
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            let rest = &s[digits..];
            if let Some(after_punct) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))
                && (after_punct.is_empty()
                    || after_punct.chars().next().is_some_and(char::is_whitespace))
            {
                s = after_punct.trim_start();
            }
        }
        if s == before {
            break;
        }
    }
    s
}

pub fn parse_review_findings(text: &str) -> (Option<String>, usize, usize) {
    let upper = text.to_ascii_uppercase();
    let mut blocker_count = 0usize;
    let mut warning_count = 0usize;
    let mut unfenced_lines = Vec::new();
    let mut in_fence = false;
    for line in upper.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        unfenced_lines.push(line);
        let finding = strip_finding_prefix(line);
        if finding.starts_with("[BLOCKER]") {
            blocker_count += 1;
        } else if finding.starts_with("[WARNING]") {
            warning_count += 1;
        }
    }
    let mut verdict = None;
    for line in unfenced_lines.iter().rev() {
        let stripped = line
            .trim()
            .trim_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '`' | '#' | '-' | '>'));
        if let Some(rest) = stripped.strip_prefix("VERDICT:") {
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| matches!(c, '*' | '`' | ',' | '.' | ';'));
            if matches!(token, "APPROVE" | "CHANGES_REQUESTED" | "COMMENT") {
                verdict = Some(token.to_owned());
                break;
            }
        }
    }
    if verdict.is_none() {
        let unfenced = unfenced_lines.join("\n");
        if contains_unnegated_verdict_keyword(&unfenced, "CHANGES_REQUESTED") {
            verdict = Some("CHANGES_REQUESTED".into());
        } else if contains_unnegated_verdict_keyword(&unfenced, "APPROVE") {
            verdict = Some("APPROVE".into());
        } else if contains_unnegated_verdict_keyword(&unfenced, "COMMENT") {
            verdict = Some("COMMENT".into());
        }
    }
    (verdict, blocker_count, warning_count)
}

pub(super) async fn run_cross_review(
    primary_opts: &DelegateOptions,
    primary_report: &DelegateReport,
    _workspace_root: Option<&Path>,
) -> CrossReviewSummary {
    let has_git_diff = !primary_report.git_diff_stat.trim().is_empty();
    if primary_report.changed_files.is_empty() && !has_git_diff {
        return CrossReviewSummary {
            status: "skipped_no_changes".into(),
            verdict: None,
            blocker_count: 0,
            warning_count: 0,
            summary: Some("Skipped cross-review: no changed_files or workspace git diff.".into()),
            review_task_id: None,
            review_chat_url: None,
            review_report_path: None,
        };
    }

    let review_models = if primary_opts.review_model_candidates.is_empty() {
        primary_opts.web_model_candidates.clone()
    } else {
        primary_opts.review_model_candidates.clone()
    };
    let goal_excerpt = truncate_utf8(&primary_opts.prompt, 1200, "\n[truncated]");
    let constraints_text = if primary_opts.constraints.is_empty() {
        "(none)".into()
    } else {
        primary_opts.constraints.join("; ")
    };
    let files_text = if primary_report.changed_files.is_empty() {
        "(see git_diff)".into()
    } else {
        primary_report.changed_files.join(", ")
    };
    let acceptance_text = if primary_report.acceptance_summary.is_empty() {
        format!("{:?}", primary_report.acceptance_passed)
    } else {
        primary_report.acceptance_summary.join("; ")
    };
    let review_prompt = format!(
        "Perform an independent read-only cross-review of the primary task changes.\n\n\
         Primary task goal:\n{goal_excerpt}\n\n\
         Constraints: {constraints_text}\n\
         Reported changed_files: {files_text}\n\
         Acceptance result: {acceptance_text}\n\n\
         Instructions:\n\
         - Use ONLY read-only tools (`git_diff`, `batch_read`, `code_search`, `code_outline`) to inspect the real diff.\n\
         - Categorize every finding with `[BLOCKER]`, `[WARNING]`, or `[NIT]`.\n\
         - Include an explicit `VERDICT: APPROVE`, `VERDICT: CHANGES_REQUESTED`, or `VERDICT: COMMENT` in the final result."
    );

    let review_opts = DelegateOptions {
        prompt: review_prompt,
        constraints: vec![
            "Strictly read-only review: do NOT modify files or run mutating commands.".into(),
        ],
        acceptance_criteria: vec![],
        acceptance_commands: vec![],
        acceptance_cwd: None,
        acceptance_timeout_sec: primary_opts.acceptance_timeout_sec,
        max_acceptance_retries: 1,
        template: Some(TaskTemplate::Review),
        context_files: primary_report.changed_files.clone(),
        attachments: Vec::new(),
        attach_any: false,
        review_feedback: None,
        port: primary_opts.port,
        cdp_port: primary_opts.cdp_port,
        mention: primary_opts.mention.clone(),
        ui_mode: primary_opts.ui_mode.clone(),
        model_source: Some("review".into()),
        task_reasoning: None,
        web_model_candidates: review_models,
        continue_chat: false,
        tab_url: None,
        force: false,
        timeout_sec: primary_opts.review_timeout_sec.max(10),
        wait_for_approval: primary_opts.wait_for_approval,
        approval_timeout_sec: primary_opts.approval_timeout_sec,
        cache_ttl_sec: 0,
        delete_chat_after: false,
        nudge_once: primary_opts.nudge_once,
        allow_text_sentinel: false,
        format: primary_opts.format,
        selectors_path: primary_opts.selectors_path.clone(),
        workspace: primary_opts.workspace.clone(),
        report_path: None,
        max_stdout_bytes: primary_opts.max_stdout_bytes,
        cross_review: false,
        review_model_candidates: vec![],
        review_timeout_sec: primary_opts.review_timeout_sec,
        fail_on_review_blocker: false,
        persist_session: false,
        batch_id: primary_opts.batch_id.clone(),
        batch_index: primary_opts.batch_index,
        allowed_write_globs: Vec::new(),
        forbidden_paths: Vec::new(),
        managed: None,
        detach: false,
        lease_owner: primary_opts
            .managed
            .as_ref()
            .map(|_| primary_report.task_id.clone()),
        allow_concurrent: primary_opts.allow_concurrent,
        require_task_id: primary_opts.require_task_id,
        base_head: None,
        launch_stagger_ms: 0,
        cancel_token: primary_opts.cancel_token.clone(),
        dispatch_paused: primary_opts.dispatch_paused.clone(),
        backend: super::DelegateBackend::Cdp,
        api_base: None,
        api_model: None,
        escalate_model: None,
        max_turns: None,
    };

    match Box::pin(execute_delegate_internal(review_opts)).await {
        Ok(rev) => {
            let combined_text = format!("{}\n{}", rev.summary, rev.blockers.join("\n"));
            let (verdict, blocker_count, warning_count) = parse_review_findings(&combined_text);
            CrossReviewSummary {
                status: rev.exit_reason,
                verdict,
                blocker_count,
                warning_count,
                summary: Some(truncate_utf8(&rev.summary, 600, "…")),
                review_task_id: Some(rev.task_id),
                review_chat_url: rev.chat_url,
                review_report_path: rev.report_path,
            }
        }
        Err(err) => CrossReviewSummary {
            status: err.kind.reason().into(),
            verdict: None,
            blocker_count: 0,
            warning_count: 0,
            summary: Some(truncate_utf8(&err.message, 400, "…")),
            review_task_id: None,
            review_chat_url: None,
            review_report_path: None,
        },
    }
}
