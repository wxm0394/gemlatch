//! Headless OpenAI-compatible SSE API worker for GemLatch (`--backend api`).
//!
//! Runs a local tool-calling loop directly against Switchyard (or any OpenAI-compatible
//! `/v1/chat/completions` endpoint) without Chrome CDP, dispatching GemLatch's sandboxed
//! tools in-process via `crate::tools::invoke_tool_local`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;

use crate::compact::compact_command_output;
use crate::guard::truncate_utf8;
use crate::read_output::sha256_hex;
use crate::runtime_state::{IsolationResult, RuntimeState, new_managed_id};
use crate::task_bus::{SubmitTaskRequest, TaskStatus};
use crate::tools::{AgentTools, ToolOptions, invoke_tool_local, openai_tool_definitions};

use super::report::{DelegateReport, FullDelegateReport};
use super::worktree;
use super::{
    DelegateError, DelegateErrorKind, DelegateOptions, EXIT_CANCELLED, EXIT_COMPLETED, EXIT_FAILED,
    EXIT_TIMED_OUT, exit_code_for_status, exit_reason_for_code,
};

pub const DEFAULT_API_BASE: &str = "http://127.0.0.1:3000/v1";
pub const DEFAULT_API_MODEL: &str = "free_route";
pub const DEFAULT_MAX_TURNS: usize = 25;

const REPEAT_CIRCUIT_BREAKER_LIMIT: usize = 3;
const CONTEXT_FOLD_TRIGGER_TURN: usize = 8;
const CONTEXT_FOLD_KEEP_RECENT_TURNS: usize = 4;
const ESCALATE_AFTER_ACCEPTANCE_FAILURES: u32 = 2;
const ESCALATION_EXTRA_TURNS: usize = 10;
const MAX_TOOL_OUTPUT_BYTES: usize = 24 * 1024;
const PER_REQUEST_TIMEOUT_SECS: u64 = 180;

const SYSTEM_PROMPT: &str = "\
You are GemLatch API Worker operating inside a sandboxed local workspace.
Use the provided tools to inspect code, apply minimal exact edits via `safe_patch`, verify changes, and finalize by calling `report_task_done`.
Rules:
1. Start by calling `get_pending_task` (or inspecting the workspace) to confirm constraints and acceptance criteria.
2. Prefer targeted `code_outline`, `code_search`, and `batch_read` over reading entire files repeatedly.
3. Combine related edits cleanly with `safe_patch`. Never invent file paths or line contents.
4. When done, ALWAYS call `report_task_done` with `status: \"completed\"`, `summary`, and `changed_files`. If server-side `acceptance_commands` fail, inspect the failure output, fix the issue, and call `report_task_done` again.
5. Never repeat the exact same tool call with identical arguments when it already returned a result.";

#[derive(Clone, Debug, Default)]
struct AccumulatedToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Clone, Debug, Default)]
struct ChatTurnResult {
    content: String,
    #[allow(dead_code)]
    reasoning_content: String,
    tool_calls: Vec<AccumulatedToolCall>,
    #[allow(dead_code)]
    finish_reason: Option<String>,
    prompt_tokens: u64,
    completion_tokens: u64,
}

#[derive(Default)]
struct SseAccumulator {
    content: String,
    reasoning_content: String,
    tool_calls: BTreeMap<usize, AccumulatedToolCall>,
    finish_reason: Option<String>,
    prompt_tokens: u64,
    completion_tokens: u64,
}

impl SseAccumulator {
    fn feed_data_line(&mut self, data: &str) {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        if let Some(usage) = val.get("usage").and_then(Value::as_object) {
            if let Some(pt) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                self.prompt_tokens = pt;
            }
            if let Some(ct) = usage.get("completion_tokens").and_then(Value::as_u64) {
                self.completion_tokens = ct;
            }
        }
        let Some(choices) = val.get("choices").and_then(Value::as_array) else {
            return;
        };
        let Some(choice) = choices.first() else {
            return;
        };
        if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(fr.to_owned());
        }
        // Handle streaming delta chunks or fallback non-streaming message objects.
        let delta = choice
            .get("delta")
            .or_else(|| choice.get("message"))
            .and_then(Value::as_object);
        let Some(delta) = delta else {
            return;
        };
        if let Some(c) = delta.get("content").and_then(Value::as_str) {
            self.content.push_str(c);
        }
        if let Some(rc) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
        {
            self.reasoning_content.push_str(rc);
        }
        if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
            for (fallback_idx, tc) in tcs.iter().enumerate() {
                let idx = tc
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(fallback_idx);
                let entry = self.tool_calls.entry(idx).or_default();
                if let Some(id) = tc.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    entry.id = id.to_owned();
                }
                if let Some(func) = tc.get("function").and_then(Value::as_object) {
                    if let Some(name) = func.get("name").and_then(Value::as_str) {
                        entry.name.push_str(name);
                    }
                    if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                        entry.arguments.push_str(args);
                    }
                }
            }
        }
    }

    fn finish(self) -> ChatTurnResult {
        let tool_calls = self
            .tool_calls
            .into_iter()
            .enumerate()
            .map(|(i, (_, mut tc))| {
                if tc.id.is_empty() {
                    tc.id = format!("call_{i}");
                }
                tc
            })
            .filter(|tc| !tc.name.is_empty())
            .collect();
        ChatTurnResult {
            content: self.content,
            reasoning_content: self.reasoning_content,
            tool_calls,
            finish_reason: self.finish_reason,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ChatMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip)]
    turn_index: usize,
    #[serde(skip)]
    folded: bool,
}

impl ChatMessage {
    fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            turn_index: 0,
            folded: false,
        }
    }

    fn user(content: impl Into<String>, turn_index: usize) -> Self {
        Self {
            role: "user".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            turn_index,
            folded: false,
        }
    }

    fn assistant(content: Option<String>, tool_calls: Option<Vec<Value>>, turn_index: usize) -> Self {
        Self {
            role: "assistant".into(),
            content,
            tool_calls,
            tool_call_id: None,
            name: None,
            turn_index,
            folded: false,
        }
    }

    fn tool(tool_call_id: String, name: String, content: String, turn_index: usize) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content),
            tool_calls: None,
            tool_call_id: Some(tool_call_id),
            name: Some(name),
            turn_index,
            folded: false,
        }
    }
}

fn normalize_completions_url(api_base: &str) -> String {
    let trimmed = api_base.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

struct ParsedHttpUrl {
    host: String,
    port: u16,
    path: String,
}

fn parse_http_url(url: &str) -> Result<ParsedHttpUrl, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("expected http:// URL, got '{url}'"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 literal [::1]:3000
        let end = stripped
            .find(']')
            .ok_or_else(|| format!("malformed IPv6 host in '{url}'"))?;
        let host = stripped[..end].to_owned();
        let after = &stripped[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| format!("invalid port in '{url}'"))?
        } else {
            80
        };
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| format!("invalid port in '{url}'"))?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 80)
    };
    if host.is_empty() {
        return Err(format!("empty host in '{url}'"));
    }
    Ok(ParsedHttpUrl {
        host,
        port,
        path: path.to_owned(),
    })
}

async fn read_sse_stream_http(
    url: &str,
    api_key: Option<&str>,
    task_id: &str,
    batch_id: Option<&str>,
    body_bytes: &[u8],
    timeout: Duration,
) -> Result<ChatTurnResult, String> {
    let parsed = parse_http_url(url)?;
    let fut = async move {
        let mut stream = TcpStream::connect((parsed.host.as_str(), parsed.port))
            .await
            .map_err(|e| format!("connect {}:{}: {e}", parsed.host, parsed.port))?;
        let host_header = if parsed.port == 80 {
            parsed.host.clone()
        } else {
            format!("{}:{}", parsed.host, parsed.port)
        };
        let mut req = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nConnection: close\r\nX-Task-Id: {}\r\n",
            parsed.path, host_header, task_id
        );
        if let Some(bid) = batch_id
            && !bid.is_empty()
        {
            req.push_str(&format!("X-Batch-Id: {bid}\r\n"));
        }
        if let Some(key) = api_key
            && !key.is_empty()
        {
            req.push_str(&format!("Authorization: Bearer {key}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n", body_bytes.len()));
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("write request headers: {e}"))?;
        stream
            .write_all(body_bytes)
            .await
            .map_err(|e| format!("write request body: {e}"))?;
        stream.flush().await.map_err(|e| format!("flush: {e}"))?;

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .await
            .map_err(|e| format!("read status line: {e}"))?;
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| format!("malformed HTTP status line: '{}'", status_line.trim()))?;

        let mut is_chunked = false;
        let mut is_sse = false;
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| format!("read headers: {e}"))?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
                is_chunked = true;
            }
            if lower.starts_with("content-type:") && lower.contains("text/event-stream") {
                is_sse = true;
            }
        }

        if !(200..300).contains(&status) {
            let err_body = read_http_body(&mut reader, is_chunked).await?;
            let preview = truncate_utf8(&err_body, 1024, "...");
            return Err(format!("HTTP {status} from {url}: {preview}"));
        }

        let mut acc = SseAccumulator::default();
        if is_sse {
            if is_chunked {
                let mut line_buf = String::new();
                loop {
                    let mut size_line = String::new();
                    let n = reader
                        .read_line(&mut size_line)
                        .await
                        .map_err(|e| format!("read chunk size: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    let hex = size_line.trim().split(';').next().unwrap_or("");
                    if hex.is_empty() {
                        continue;
                    }
                    let chunk_len = usize::from_str_radix(hex, 16)
                        .map_err(|e| format!("invalid chunk size '{hex}': {e}"))?;
                    if chunk_len == 0 {
                        break;
                    }
                    let mut chunk = vec![0u8; chunk_len];
                    reader
                        .read_exact(&mut chunk)
                        .await
                        .map_err(|e| format!("read chunk body: {e}"))?;
                    let mut crlf = [0u8; 2];
                    let _ = reader.read_exact(&mut crlf).await;
                    line_buf.push_str(&String::from_utf8_lossy(&chunk));
                    while let Some(pos) = line_buf.find('\n') {
                        let line = line_buf[..pos].trim_end_matches('\r').to_owned();
                        line_buf.drain(..=pos);
                        if let Some(data) = line.strip_prefix("data:") {
                            acc.feed_data_line(data);
                        }
                    }
                }
                if let Some(data) = line_buf.trim().strip_prefix("data:") {
                    acc.feed_data_line(data);
                }
            } else {
                loop {
                    let mut line = String::new();
                    let n = reader
                        .read_line(&mut line)
                        .await
                        .map_err(|e| format!("read SSE line: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if let Some(data) = trimmed.strip_prefix("data:") {
                        acc.feed_data_line(data);
                    }
                }
            }
            Ok(acc.finish())
        } else {
            let raw = read_http_body(&mut reader, is_chunked).await?;
            // Some endpoints ignore stream=true or return SSE without content-type header.
            if raw.lines().any(|l| l.starts_with("data:")) {
                for line in raw.lines() {
                    if let Some(data) = line.strip_prefix("data:") {
                        acc.feed_data_line(data);
                    }
                }
            } else {
                acc.feed_data_line(&raw);
            }
            Ok(acc.finish())
        }
    };

    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| format!("API request timed out after {}s", timeout.as_secs()))?
}

async fn read_http_body<R: AsyncBufReadExt + AsyncReadExt + Unpin>(
    reader: &mut R,
    is_chunked: bool,
) -> Result<String, String> {
    if !is_chunked {
        let mut buf = Vec::new();
        reader
            .read_to_end(&mut buf)
            .await
            .map_err(|e| format!("read response body: {e}"))?;
        return Ok(String::from_utf8_lossy(&buf).into_owned());
    }
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader
            .read_line(&mut size_line)
            .await
            .map_err(|e| format!("read chunk size: {e}"))?;
        if n == 0 {
            break;
        }
        let hex = size_line.trim().split(';').next().unwrap_or("");
        if hex.is_empty() {
            continue;
        }
        let chunk_len = usize::from_str_radix(hex, 16)
            .map_err(|e| format!("invalid chunk size '{hex}': {e}"))?;
        if chunk_len == 0 {
            break;
        }
        let mut chunk = vec![0u8; chunk_len];
        reader
            .read_exact(&mut chunk)
            .await
            .map_err(|e| format!("read chunk data: {e}"))?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf).await;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

async fn read_sse_stream_https_curl(
    url: &str,
    api_key: Option<&str>,
    task_id: &str,
    batch_id: Option<&str>,
    body_bytes: &[u8],
    timeout: Duration,
) -> Result<ChatTurnResult, String> {
    let mut cmd = Command::new("curl");
    cmd.arg("-sS")
        .arg("-N")
        .arg("--fail-with-body")
        .arg("--max-time")
        .arg(timeout.as_secs().max(10).to_string())
        .arg("-X")
        .arg("POST")
        .arg("-H")
        .arg("Content-Type: application/json")
        .arg("-H")
        .arg("Accept: text/event-stream")
        .arg("-H")
        .arg(format!("X-Task-Id: {task_id}"));
    if let Some(bid) = batch_id
        && !bid.is_empty()
    {
        cmd.arg("-H").arg(format!("X-Batch-Id: {bid}"));
    }
    if let Some(key) = api_key
        && !key.is_empty()
    {
        cmd.arg("-H").arg(format!("Authorization: Bearer {key}"));
    }
    cmd.arg("--data-binary")
        .arg("@-")
        .arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn curl for HTTPS endpoint '{url}': {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(body_bytes)
            .await
            .map_err(|e| format!("write request body to curl stdin: {e}"))?;
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "curl stdout unavailable".to_owned())?;
    let mut reader = BufReader::new(stdout);
    let mut acc = SseAccumulator::default();
    let mut raw_fallback = String::new();
    let mut saw_sse = false;
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("read curl stdout: {e}"))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(data) = trimmed.strip_prefix("data:") {
            saw_sse = true;
            acc.feed_data_line(data);
        } else if !saw_sse && raw_fallback.len() < 256 * 1024 {
            raw_fallback.push_str(&line);
        }
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(|e| format!("wait curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let body = truncate_utf8(&raw_fallback, 512, "...");
        return Err(format!(
            "HTTPS request to {url} failed ({}): {} {}",
            output.status,
            stderr.trim(),
            body.trim()
        ));
    }
    if !saw_sse && !raw_fallback.trim().is_empty() {
        acc.feed_data_line(&raw_fallback);
    }
    Ok(acc.finish())
}

async fn stream_chat_completion(
    api_base: &str,
    api_key: Option<&str>,
    model: &str,
    task_id: &str,
    batch_id: Option<&str>,
    messages: &[ChatMessage],
    tools: &[Value],
    timeout: Duration,
) -> Result<ChatTurnResult, String> {
    let url = normalize_completions_url(api_base);
    let payload = json!({
        "model": model,
        "messages": messages,
        "tools": tools,
        "tool_choice": "auto",
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    let body_bytes =
        serde_json::to_vec(&payload).map_err(|e| format!("serialize chat payload: {e}"))?;
    if url.starts_with("https://") {
        read_sse_stream_https_curl(&url, api_key, task_id, batch_id, &body_bytes, timeout).await
    } else {
        read_sse_stream_http(&url, api_key, task_id, batch_id, &body_bytes, timeout).await
    }
}

fn canonical_args_hash(tool_name: &str, args: &Value) -> String {
    let serialized = serde_json::to_string(args).unwrap_or_default();
    let combined = format!("{tool_name}\n{serialized}");
    sha256_hex(combined.as_bytes())
}

/// Sliding context folding: after `CONTEXT_FOLD_TRIGGER_TURN` turns, collapses older
/// bulky read/search tool outputs outside the last `CONTEXT_FOLD_KEEP_RECENT_TURNS` turns
/// into 1-line summaries preserving file/line hints so small models don't lose coherence.
fn fold_old_context(messages: &mut [ChatMessage], current_turn: usize) -> usize {
    if current_turn <= CONTEXT_FOLD_TRIGGER_TURN {
        return 0;
    }
    let cutoff = current_turn.saturating_sub(CONTEXT_FOLD_KEEP_RECENT_TURNS);
    let mut folded_count = 0usize;
    for msg in messages.iter_mut() {
        if msg.role != "tool" || msg.folded || msg.turn_index == 0 || msg.turn_index > cutoff {
            continue;
        }
        let tool_name = msg.name.as_deref().unwrap_or("tool");
        if !matches!(
            tool_name,
            "batch_read" | "code_search" | "workspace_snapshot" | "code_outline"
        ) {
            continue;
        }
        let Some(ref raw) = msg.content else {
            continue;
        };
        if raw.len() <= 320 {
            continue;
        }
        let first_hint = raw
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| truncate_utf8(l.trim(), 160, "..."))
            .unwrap_or_else(|| "(empty)".to_owned());
        let line_count = raw.lines().count();
        msg.content = Some(format!(
            "[folded turn {} {} ({}B, {} lines): {}]",
            msg.turn_index,
            tool_name,
            raw.len(),
            line_count,
            first_hint
        ));
        msg.folded = true;
        folded_count += 1;
    }
    folded_count
}

fn resolve_allowlist_path(workspace_root: &Path) -> PathBuf {
    let canon_ws = fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let is_safe_outside = |p: &Path| -> bool {
        if !p.is_file() {
            return false;
        }
        let canon = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        !canon.starts_with(&canon_ws)
    };
    if let Ok(env_path) = std::env::var("GEMLATCH_ALLOWLIST") {
        let p = PathBuf::from(env_path);
        if is_safe_outside(&p) {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let beside = dir.join("allowlist.toml");
        if is_safe_outside(&beside) {
            return beside;
        }
    }
    if let Some(home) = std::env::home_dir() {
        for rel in [".config/gemlatch/allowlist.toml", ".gemlatch/allowlist.toml"] {
            let candidate = home.join(rel);
            if is_safe_outside(&candidate) {
                return candidate;
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cwd_al = cwd.join("allowlist.toml");
        if is_safe_outside(&cwd_al) {
            return cwd_al;
        }
    }
    let fallback = std::env::temp_dir().join("gemlatch-api-worker-allowlist.toml");
    if !fallback.is_file() {
        let _ = fs::write(&fallback, "[presets]
");
    }
    fallback
}

fn build_user_prompt(opts: &DelegateOptions, task_id: &str) -> String {
    let mut out = format!("Task ID: {task_id}\n\n## Objective\n{}\n", opts.prompt.trim());
    if !opts.constraints.is_empty() {
        out.push_str("\n## Constraints\n");
        for c in &opts.constraints {
            out.push_str(&format!("- {c}\n"));
        }
    }
    if !opts.acceptance_criteria.is_empty() {
        out.push_str("\n## Acceptance Criteria\n");
        for a in &opts.acceptance_criteria {
            out.push_str(&format!("- {a}\n"));
        }
    }
    if !opts.acceptance_commands.is_empty() {
        out.push_str("\n## Server-Side Acceptance Commands (verified on report_task_done)\n");
        for cmd in &opts.acceptance_commands {
            out.push_str(&format!("- `{cmd}`\n"));
        }
    }
    if !opts.context_files.is_empty() {
        out.push_str("\n## Relevant Context Files\n");
        for f in &opts.context_files {
            out.push_str(&format!("- `{f}`\n"));
        }
    }
    if let Some(ref fb) = opts.review_feedback
        && !fb.trim().is_empty()
    {
        out.push_str(&format!("\n## Review Feedback\n{}\n", fb.trim()));
    }
    out.push_str("\nCall `report_task_done` once finished.");
    out
}

fn write_report_file(
    workspace_root: &Path,
    explicit_path: Option<&Path>,
    full: &FullDelegateReport,
) -> Option<String> {
    let target = explicit_path.map(PathBuf::from).unwrap_or_else(|| {
        workspace_root
            .join(".mcp-trash")
            .join("reports")
            .join(format!("{}.json", full.task_id))
    });
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json_str) = serde_json::to_string_pretty(full)
        && fs::write(&target, json_str).is_ok()
    {
        return Some(target.to_string_lossy().into_owned());
    }
    None
}

async fn collect_git_diff_stat(root: &Path) -> String {
    let Ok(out) = crate::git_diff::git(root)
        .args(["diff", "--stat"])
        .output()
        .await
    else {
        return String::new();
    };
    if !out.status.success() {
        return String::new();
    }
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Executes a delegated task headlessly via an OpenAI-compatible API backend (Switchyard).
pub async fn execute_api_delegate(opts: DelegateOptions) -> Result<DelegateReport, DelegateError> {
    let started = Instant::now();
    let cancel = opts.cancel_token.clone().unwrap_or_default();
    let overall_deadline = Instant::now() + Duration::from_secs(opts.timeout_sec.max(30));

    let workspace_root = match opts.workspace.clone() {
        Some(p) => p,
        None => std::env::current_dir().map_err(|e| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("resolve current working directory: {e}"),
            )
        })?,
    };
    let workspace_root = fs::canonicalize(&workspace_root).unwrap_or(workspace_root);

    let api_base = opts
        .api_base
        .clone()
        .or_else(|| std::env::var("SWITCHYARD_URL").ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_API_BASE.to_owned());
    let api_key = std::env::var("SWITCHYARD_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let initial_model = opts
        .api_model
        .clone()
        .or_else(|| std::env::var("SWITCHYARD_API_MODEL").ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_API_MODEL.to_owned());
    let escalate_model = opts
        .escalate_model
        .clone()
        .or_else(|| std::env::var("SWITCHYARD_ESCALATE_MODEL").ok())
        .filter(|s| !s.trim().is_empty() && s.trim() != initial_model.trim());
    let base_max_turns = opts.max_turns.unwrap_or(DEFAULT_MAX_TURNS).clamp(1, 200);

    // Optional worktree isolation (reusing GemLatch's exact worktree lifecycle).
    let managed_req = opts.managed.clone();
    let task_lease_id = new_managed_id();
    let mut runtime_state: Option<RuntimeState> = None;
    let mut lease_opt = None;
    let active_root = if let Some(ref mreq) = managed_req
        && mreq.isolate
    {
        let rt = RuntimeState::open(&workspace_root, opts.port).map_err(|e| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("initialize runtime state for worktree isolation: {e}"),
            )
        })?;
        let lease = worktree::prepare(&workspace_root, &task_lease_id, mreq)
            .await
            .map_err(|e| {
                DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("prepare isolation worktree: {e}"),
                )
            })?;
        worktree::create(&lease, &rt).await.map_err(|e| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("create isolation worktree: {e}"),
            )
        })?;
        worktree::validate_checkout(&lease).map_err(|e| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("validate isolation checkout: {e}"),
            )
        })?;
        let active = lease.active_root.clone();
        runtime_state = Some(rt);
        lease_opt = Some(lease);
        active
    } else {
        workspace_root.clone()
    };

    // Build local in-process AgentTools + TaskBus.
    let allowlist_path = resolve_allowlist_path(&active_root);
    let mut tools = AgentTools::new(&active_root, &allowlist_path)
        .map_err(|e| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("initialize local AgentTools: {e}"),
            )
        })?
        .with_delegate(true)
        .map_err(|e| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("enable TaskBus on local AgentTools: {e}"),
            )
        })?;

    if let Some(ref lease) = lease_opt
        && let Some(ref iso) = lease.isolation
    {
        tools = tools.with_isolation(iso.branch.clone(), iso.cargo_target_dir.clone());
    }
    if !opts.allowed_write_globs.is_empty() || !opts.forbidden_paths.is_empty() {
        tools = tools.with_write_confinement(true);
    }
    if opts
        .acceptance_commands
        .iter()
        .any(|cmd| !cmd.trim().starts_with("preset:"))
    {
        tools = tools.with_shell_exec(true);
    }

    let task_bus = tools.task_bus().ok_or_else(|| {
        DelegateError::new(
            DelegateErrorKind::LocalError,
            "local AgentTools missing TaskBus after with_delegate(true)",
        )
    })?;

    let submitted = task_bus
        .submit_task(SubmitTaskRequest {
            prompt: opts.prompt.clone(),
            mode: None,
            constraints: opts.constraints.clone(),
            acceptance_criteria: opts.acceptance_criteria.clone(),
            acceptance_commands: opts.acceptance_commands.clone(),
            acceptance_cwd: opts.acceptance_cwd.clone(),
            acceptance_timeout_sec: Some(opts.acceptance_timeout_sec),
            max_acceptance_retries: Some(opts.max_acceptance_retries.max(1)),
            template: opts.template,
            context_files: opts.context_files.clone(),
            allowed_write_globs: opts.allowed_write_globs.clone(),
            forbidden_paths: opts.forbidden_paths.clone(),
            managed: managed_req.clone(),
            lease_owner: opts.lease_owner.clone(),
            workspace_root: Some(active_root.clone()),
            review_feedback: opts.review_feedback.clone(),
            base_head: opts.base_head.clone(),
            batch_id: opts.batch_id.clone(),
            batch_index: opts.batch_index,
            allow_concurrent: false,
            require_task_id: false,
            force: true,
        })
        .map_err(|e| {
            DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("submit local API worker task: {e}"),
            )
        })?;
    let task_id = submitted.task_id.clone();
    tools = tools.with_bound_task(task_id.clone());
    let core = Arc::new(tools);

    let tool_defs = openai_tool_definitions(ToolOptions {
        allow_shell_exec: false,
        enable_delegate: true,
        allow_read_image: false,
        readonly_hints_all: false,
    });

    let mut messages = vec![
        ChatMessage::system(SYSTEM_PROMPT),
        ChatMessage::user(build_user_prompt(&opts, &task_id), 0),
    ];

    let mut active_model = initial_model.clone();
    let mut escalated_from: Option<String> = None;
    let mut max_turns = base_max_turns;
    let mut turns_used: usize = 0;
    let mut total_tool_calls: u64 = 0;
    let mut total_prompt_tokens: u64 = 0;
    let mut total_completion_tokens: u64 = 0;

    let mut last_call_sig: Option<String> = None;
    let mut consecutive_same_calls: usize = 0;
    let mut consecutive_acceptance_failures: u32 = 0;
    let mut worker_error: Option<String> = None;
    let mut final_assistant_text = String::new();

    // Helper closure-like loop.
    loop {
        if cancel.is_cancelled() {
            worker_error = Some("cancelled by user".into());
            break;
        }
        if Instant::now() >= overall_deadline {
            worker_error = Some(format!(
                "API worker timed out after {}s",
                opts.timeout_sec.max(30)
            ));
            break;
        }
        if turns_used >= max_turns {
            if escalated_from.is_none()
                && let Some(ref esc) = escalate_model
            {
                let diff_preview = invoke_tool_local(
                    core.clone(),
                    "git_diff",
                    json!({ "max_bytes": 16384 }),
                    cancel.clone(),
                )
                .await
                .map(|(t, _)| t)
                .unwrap_or_default();
                escalated_from = Some(active_model.clone());
                active_model = esc.clone();
                max_turns += ESCALATION_EXTRA_TURNS;
                last_call_sig = None;
                consecutive_same_calls = 0;
                messages.push(ChatMessage::user(
                    format!(
                        "[ESCALATION] Primary model '{}' reached max turns ({}) without completing. You are now running on escalated model '{}'.\n\nCurrent git diff:\n{}\n\nFinish the task cleanly and call `report_task_done`.",
                        escalated_from.as_deref().unwrap_or(""),
                        base_max_turns,
                        active_model,
                        truncate_utf8(&diff_preview, 8192, "...[diff truncated]"),
                    ),
                    turns_used,
                ));
            } else {
                worker_error = Some(format!("reached max_turns limit ({max_turns}) without task completion"));
                break;
            }
        }

        turns_used += 1;
        let _ = fold_old_context(&mut messages, turns_used);

        let remaining = overall_deadline.saturating_duration_since(Instant::now());
        let req_timeout = remaining.min(Duration::from_secs(PER_REQUEST_TIMEOUT_SECS));

        let turn_res = match stream_chat_completion(
            &api_base,
            api_key.as_deref(),
            &active_model,
            &task_id,
            opts.batch_id.as_deref(),
            &messages,
            &tool_defs,
            req_timeout,
        )
        .await
        {
            Ok(res) => res,
            Err(err) => {
                worker_error = Some(format!("API call failed on model '{active_model}': {err}"));
                break;
            }
        };

        total_prompt_tokens = total_prompt_tokens.saturating_add(turn_res.prompt_tokens);
        total_completion_tokens = total_completion_tokens.saturating_add(turn_res.completion_tokens);

        if !turn_res.content.trim().is_empty() {
            final_assistant_text = turn_res.content.clone();
        }

        if turn_res.tool_calls.is_empty() {
            messages.push(ChatMessage::assistant(
                Some(turn_res.content.clone()),
                None,
                turns_used,
            ));
            // Check if task is already terminal; otherwise nudge once to call report_task_done.
            if let Ok(snap) = task_bus.get_task(&task_id)
                && snap.task.status.is_terminal()
            {
                break;
            }
            messages.push(ChatMessage::user(
                "You returned text without calling a tool. Either continue using tools to complete the task or call `report_task_done` now.",
                turns_used,
            ));
            continue;
        }

        let assistant_tool_calls_json: Vec<Value> = turn_res
            .tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": if tc.arguments.trim().is_empty() { "{}" } else { &tc.arguments },
                    }
                })
            })
            .collect();

        messages.push(ChatMessage::assistant(
            if turn_res.content.is_empty() {
                None
            } else {
                Some(turn_res.content.clone())
            },
            Some(assistant_tool_calls_json),
            turns_used,
        ));

        let mut tripped_breaker = false;
        let mut need_escalation_reason: Option<String> = None;
        let mut task_finished = false;

        for tc in &turn_res.tool_calls {
            total_tool_calls += 1;
            let parsed_args: Value = if tc.arguments.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&tc.arguments).unwrap_or_else(|_| json!({}))
            };

            let sig = canonical_args_hash(&tc.name, &parsed_args);
            if last_call_sig.as_deref() == Some(sig.as_str()) {
                consecutive_same_calls += 1;
            } else {
                last_call_sig = Some(sig);
                consecutive_same_calls = 1;
            }

            if consecutive_same_calls >= REPEAT_CIRCUIT_BREAKER_LIMIT {
                tripped_breaker = true;
                messages.push(ChatMessage::tool(
                    tc.id.clone(),
                    tc.name.clone(),
                    format!(
                        "[CIRCUIT BREAKER] Tool '{}' was called {} consecutive times with identical arguments. Loop interrupted.",
                        tc.name, consecutive_same_calls
                    ),
                    turns_used,
                ));
                need_escalation_reason = Some(format!(
                    "dead-loop circuit breaker triggered ({} consecutive identical '{}' calls)",
                    consecutive_same_calls, tc.name
                ));
                break;
            }

            let mut call_args = parsed_args;
            if matches!(tc.name.as_str(), "get_pending_task" | "report_task_done")
                && let Some(obj) = call_args.as_object_mut()
            {
                obj.entry("task_id".to_owned())
                    .or_insert_with(|| Value::String(task_id.clone()));
                if tc.name == "report_task_done"
                    && !obj.contains_key("acceptance_attempt")
                    && let Ok(snap) = task_bus.get_task(&task_id)
                    && snap.task.acceptance_attempts > 0
                {
                    obj.insert(
                        "acceptance_attempt".to_owned(),
                        Value::Number((snap.task.acceptance_attempts + 1).into()),
                    );
                }
            }

            let (raw_output, _is_err) =
                match invoke_tool_local(core.clone(), &tc.name, call_args, cancel.clone()).await {
                    Ok(res) => res,
                    Err(e) => (format!("[ERROR] {e}"), true),
                };

            let compacted = if raw_output.len() > MAX_TOOL_OUTPUT_BYTES {
                let c = compact_command_output(&raw_output, MAX_TOOL_OUTPUT_BYTES);
                c.text
            } else {
                raw_output.clone()
            };

            messages.push(ChatMessage::tool(
                tc.id.clone(),
                tc.name.clone(),
                compacted,
                turns_used,
            ));

            if tc.name == "report_task_done" {
                if let Ok(snap) = task_bus.get_task(&task_id) {
                    if snap.task.status.is_terminal() {
                        task_finished = true;
                        break;
                    }
                    // Acceptance gate rejected the attempt and kept task active for retry.
                    if let Some(last_attempt) = snap.task.acceptance_history.last()
                        && !last_attempt.passed
                    {
                        consecutive_acceptance_failures += 1;
                        let last_acceptance_error = last_attempt
                            .results
                            .iter()
                            .filter(|r| !r.passed)
                            .map(|r| format!("{}: exit={:?} {}", r.command, r.exit_code, r.output_tail))
                            .collect::<Vec<_>>()
                            .join("\n");
                        if consecutive_acceptance_failures >= ESCALATE_AFTER_ACCEPTANCE_FAILURES
                            && escalated_from.is_none()
                            && escalate_model.is_some()
                        {
                            need_escalation_reason = Some(format!(
                                "acceptance_commands failed {} consecutive times:\n{}",
                                consecutive_acceptance_failures, last_acceptance_error
                            ));
                            break;
                        }
                    }
                }
            }
        }

        if task_finished {
            break;
        }

        if let Some(reason) = need_escalation_reason {
            if escalated_from.is_none()
                && let Some(ref esc) = escalate_model
            {
                let diff_preview = invoke_tool_local(
                    core.clone(),
                    "git_diff",
                    json!({ "max_bytes": 16384 }),
                    cancel.clone(),
                )
                .await
                .map(|(t, _)| t)
                .unwrap_or_default();
                escalated_from = Some(active_model.clone());
                active_model = esc.clone();
                max_turns = max_turns.max(turns_used + ESCALATION_EXTRA_TURNS);
                last_call_sig = None;
                consecutive_same_calls = 0;
                messages.push(ChatMessage::user(
                    format!(
                        "[ESCALATION] Primary model '{}' escalated to '{}' because: {}\n\nCurrent git diff:\n{}\n\nFix the remaining issue directly and call `report_task_done`.",
                        escalated_from.as_deref().unwrap_or(""),
                        active_model,
                        reason,
                        truncate_utf8(&diff_preview, 8192, "...[diff truncated]"),
                    ),
                    turns_used,
                ));
                continue;
            } else if tripped_breaker {
                worker_error = Some(reason);
                break;
            }
        }
    }

    // Read final task state from local TaskBus.
    let task_snap = task_bus.get_task(&task_id).ok();
    let (status, exit_code, summary, changed_files, acceptance_passed, acceptance_attempts, acceptance_summary, acceptance_history, verification, risk_points, questions, blockers) =
        if let Some(snap) = task_snap {
            let t = snap.task;
            let base = DelegateReport::from_task(&t);
            let (st, ec) = if t.status.is_terminal() {
                (t.status, exit_code_for_status(t.status))
            } else if cancel.is_cancelled() {
                (TaskStatus::Cancelled, EXIT_CANCELLED)
            } else if worker_error
                .as_deref()
                .is_some_and(|e| e.contains("timed out"))
            {
                (TaskStatus::TimedOut, EXIT_TIMED_OUT)
            } else {
                (TaskStatus::Failed, EXIT_FAILED)
            };
            let sum = if !base.summary.is_empty() {
                base.summary
            } else if !final_assistant_text.is_empty() {
                truncate_utf8(&final_assistant_text, 1024, "...")
            } else {
                worker_error.clone().unwrap_or_default()
            };
            let verification = t.report.as_ref().and_then(|r| r.verification.clone());
            (
                st,
                ec,
                sum,
                base.changed_files,
                base.acceptance_passed,
                base.acceptance_attempts,
                base.acceptance_summary,
                t.acceptance_history,
                verification,
                base.risk_points,
                base.questions,
                base.blockers,
            )
        } else {
            (
                TaskStatus::Failed,
                EXIT_FAILED,
                worker_error.clone().unwrap_or_default(),
                Vec::new(),
                None,
                0,
                Vec::new(),
                Vec::new(),
                None,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
        };

    let git_diff_stat = collect_git_diff_stat(&active_root).await;
    let ledger_summary = core.ledger_summary();

    // Collect isolated worktree (commits to branch or exports patch, cleans up temp checkout).
    let isolation: Option<IsolationResult> = if let (Some(lease), Some(rt)) = (&lease_opt, &runtime_state) {
        let success = exit_code == EXIT_COMPLETED;
        match worktree::collect(lease, rt, success, core.redactor()).await {
            Ok(res) => res,
            Err(err) => {
                worker_error = Some(match worker_error {
                    Some(prev) => format!("{prev}; worktree collect failed: {err}"),
                    None => format!("worktree collect failed: {err}"),
                });
                None
            }
        }
    } else {
        None
    };

    let duration_ms = started.elapsed().as_millis() as u64;
    let exit_reason = exit_reason_for_code(exit_code).to_owned();

    let mut full_report = FullDelegateReport {
        task_id: task_id.clone(),
        status,
        exit_code,
        exit_reason: exit_reason.clone(),
        duration_ms,
        mcp_tool_calls: total_tool_calls,
        chat_url: None,
        ui_mode: None,
        web_model: None,
        requested_models: vec![initial_model.clone()],
        report_path: None,
        acceptance_passed,
        acceptance_attempts,
        acceptance_summary: acceptance_summary.clone(),
        acceptance_history,
        summary: summary.clone(),
        changed_files: changed_files.clone(),
        verification,
        symbol_summary: None,
        git_diff_stat: git_diff_stat.clone(),
        ledger_summary,
        risk_points: risk_points.clone(),
        questions: questions.clone(),
        blockers: blockers.clone(),
        partial_output: exit_code != EXIT_COMPLETED,
        web_reply_excerpt: None,
        action_required: None,
        review: None,
        isolation: isolation.clone(),
        retry_after_sec: None,
        worker_error: worker_error.clone(),
        report_copy_error: None,
        report_copy_pending_since: None,
        model_source: Some("api_worker".into()),
        prompt_truncated_bytes: 0,
        target_id: None,
        send_phase: None,
        metrics: Default::default(),
        backend: Some("api".into()),
        api_model: Some(active_model.clone()),
        escalated_from: escalated_from.clone(),
        turns_used: Some(turns_used),
        prompt_tokens: Some(total_prompt_tokens),
        completion_tokens: Some(total_completion_tokens),
    };

    let written_path = write_report_file(&workspace_root, opts.report_path.as_deref(), &full_report);
    full_report.report_path = written_path.clone();

    Ok(DelegateReport {
        task_id,
        status,
        exit_code,
        exit_reason,
        duration_ms,
        mcp_tool_calls: total_tool_calls,
        chat_url: None,
        ui_mode: None,
        web_model: None,
        requested_models: vec![initial_model],
        report_path: written_path,
        acceptance_passed,
        acceptance_attempts,
        acceptance_summary,
        summary,
        changed_files,
        git_diff_stat,
        risk_points,
        questions,
        blockers,
        partial_output: exit_code != EXIT_COMPLETED,
        web_reply_excerpt: None,
        action_required: None,
        review: None,
        isolation,
        retry_after_sec: None,
        worker_error,
        report_copy_error: None,
        report_copy_pending_since: None,
        model_source: Some("api_worker".into()),
        prompt_truncated_bytes: 0,
        target_id: None,
        send_phase: None,
        metrics: Default::default(),
        backend: Some("api".into()),
        api_model: Some(active_model),
        escalated_from,
        turns_used: Some(turns_used),
        prompt_tokens: Some(total_prompt_tokens),
        completion_tokens: Some(total_completion_tokens),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use axum::{Router, extract::State, http::HeaderMap, response::IntoResponse, routing::post};

    fn make_base_opts(workspace: PathBuf, api_base: String) -> DelegateOptions {
        DelegateOptions {
            prompt: "Update hello.txt to say hello world".into(),
            constraints: vec![],
            acceptance_criteria: vec![],
            acceptance_commands: vec![],
            acceptance_cwd: None,
            acceptance_timeout_sec: 30,
            max_acceptance_retries: 3,
            template: None,
            context_files: vec![],
            attachments: vec![],
            attach_any: false,
            review_feedback: None,
            port: 3006,
            cdp_port: 9222,
            mention: None,
            ui_mode: None,
            model_source: None,
            task_reasoning: None,
            web_model_candidates: vec![],
            continue_chat: false,
            tab_url: None,
            force: false,
            timeout_sec: 60,
            wait_for_approval: false,
            approval_timeout_sec: 180,
            cache_ttl_sec: 0,
            delete_chat_after: false,
            nudge_once: true,
            allow_text_sentinel: false,
            format: super::super::OutputFormat::Json,
            selectors_path: None,
            workspace: Some(workspace),
            report_path: None,
            max_stdout_bytes: 8192,
            cross_review: false,
            review_model_candidates: vec![],
            review_timeout_sec: 300,
            fail_on_review_blocker: false,
            persist_session: false,
            batch_id: Some("batch_test_01".into()),
            batch_index: Some(0),
            allowed_write_globs: vec![],
            forbidden_paths: vec![],
            managed: None,
            detach: false,
            lease_owner: None,
            allow_concurrent: true,
            require_task_id: false,
            base_head: None,
            launch_stagger_ms: 0,
            cancel_token: None,
            dispatch_paused: None,
            backend: super::super::DelegateBackend::Api,
            api_base: Some(api_base),
            api_model: Some("free_route".into()),
            escalate_model: None,
            max_turns: Some(15),
        }
    }

    fn sse_tool_call_response(call_id: &str, name: &str, args: &str) -> String {
        let chunk1 = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": call_id,
                        "type": "function",
                        "function": { "name": name, "arguments": "" }
                    }]
                }
            }]
        });
        let chunk2 = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": { "arguments": args }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": { "prompt_tokens": 120, "completion_tokens": 45 }
        });
        format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
    }

    #[tokio::test]
    async fn api_worker_executes_tools_and_sends_batch_headers() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("hello.txt"), "hello old\n").unwrap();

        #[derive(Default)]
        struct MockState {
            step: usize,
            seen_batch_ids: Vec<String>,
            seen_task_ids: Vec<String>,
            seen_models: Vec<String>,
        }
        let state = Arc::new(Mutex::new(MockState::default()));

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|State(st): State<Arc<Mutex<MockState>>>, headers: HeaderMap, body: String| async move {
                    let req_json: Value = serde_json::from_str(&body).unwrap();
                    let model = req_json["model"].as_str().unwrap_or("").to_owned();
                    let mut guard = st.lock().unwrap();
                    guard.seen_models.push(model);
                    if let Some(b) = headers.get("x-batch-id").and_then(|v| v.to_str().ok()) {
                        guard.seen_batch_ids.push(b.to_owned());
                    }
                    if let Some(t) = headers.get("x-task-id").and_then(|v| v.to_str().ok()) {
                        guard.seen_task_ids.push(t.to_owned());
                    }
                    let step = guard.step;
                    guard.step += 1;
                    drop(guard);

                    let sse = match step {
                        0 => sse_tool_call_response(
                            "call_1",
                            "batch_read",
                            r#"{"requests":[{"path":"hello.txt","start_line":1,"end_line":5}]}"#,
                        ),
                        1 => sse_tool_call_response(
                            "call_2",
                            "safe_patch",
                            r#"{"edits":[{"path":"hello.txt","old_str":"hello old","new_str":"hello world"}]}"#,
                        ),
                        _ => sse_tool_call_response(
                            "call_3",
                            "report_task_done",
                            r#"{"status":"completed","summary":"Updated hello.txt","changed_files":["hello.txt"]}"#,
                        ),
                    };
                    ([("content-type", "text/event-stream")], sse).into_response()
                }),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let opts = make_base_opts(dir.path().to_path_buf(), format!("http://{addr}/v1"));
        let report = execute_api_delegate(opts).await.expect("api delegate ok");
        server.abort();

        assert_eq!(report.exit_code, EXIT_COMPLETED);
        assert_eq!(report.backend.as_deref(), Some("api"));
        assert_eq!(report.api_model.as_deref(), Some("free_route"));
        assert_eq!(report.turns_used, Some(3));
        assert_eq!(report.prompt_tokens, Some(360));
        assert_eq!(report.completion_tokens, Some(135));
        assert_eq!(fs::read_to_string(dir.path().join("hello.txt")).unwrap(), "hello world\n");

        let guard = state.lock().unwrap();
        assert_eq!(guard.seen_batch_ids.len(), 3);
        assert!(guard.seen_batch_ids.iter().all(|b| b == "batch_test_01"));
        assert_eq!(guard.seen_task_ids.len(), 3);
    }

    #[tokio::test]
    async fn api_worker_circuit_breaker_escalates_on_3_identical_calls() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("hello.txt"), "hello old\n").unwrap();

        let models_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|State(st): State<Arc<Mutex<Vec<String>>>>, body: String| async move {
                    let req_json: Value = serde_json::from_str(&body).unwrap();
                    let model = req_json["model"].as_str().unwrap_or("").to_owned();
                    st.lock().unwrap().push(model.clone());
                    let sse = if model == "free_route" {
                        // Small model stuck calling identical batch_read over and over.
                        sse_tool_call_response(
                            "call_loop",
                            "batch_read",
                            r#"{"requests":[{"path":"hello.txt","start_line":1,"end_line":2}]}"#,
                        )
                    } else {
                        // Escalated model finishes immediately.
                        sse_tool_call_response(
                            "call_done",
                            "report_task_done",
                            r#"{"status":"completed","summary":"Escalated model resolved loop","changed_files":[]}"#,
                        )
                    };
                    ([("content-type", "text/event-stream")], sse).into_response()
                }),
            )
            .with_state(models_seen.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut opts = make_base_opts(dir.path().to_path_buf(), format!("http://{addr}/v1"));
        opts.escalate_model = Some("gemini-pro".into());
        let report = execute_api_delegate(opts).await.expect("escalated delegate ok");
        server.abort();

        assert_eq!(report.exit_code, EXIT_COMPLETED);
        assert_eq!(report.escalated_from.as_deref(), Some("free_route"));
        assert_eq!(report.api_model.as_deref(), Some("gemini-pro"));
        let seen = models_seen.lock().unwrap();
        assert_eq!(seen.as_slice(), &["free_route", "free_route", "free_route", "gemini-pro"]);
    }

    #[test]
    fn sliding_context_folding_compacts_old_reads_only() {
        let big = "line1: src/main.rs\n".repeat(40);
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::tool("c1".into(), "batch_read".into(), big.clone(), 2),
            ChatMessage::tool("c2".into(), "batch_read".into(), big.clone(), 7),
        ];
        let folded = fold_old_context(&mut msgs, 9);
        assert_eq!(folded, 1);
        assert!(msgs[1].content.as_deref().unwrap().starts_with("[folded turn 2 batch_read"));
        assert_eq!(msgs[2].content.as_deref().unwrap(), big.as_str());
    }

    #[tokio::test]
    async fn api_worker_escalates_after_two_acceptance_failures() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("status.txt"), "broken\n").unwrap();

        let models_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|State(st): State<Arc<Mutex<Vec<String>>>>, body: String| async move {
                    let req_json: Value = serde_json::from_str(&body).unwrap();
                    let model = req_json["model"].as_str().unwrap_or("").to_owned();
                    let mut guard = st.lock().unwrap();
                    guard.push(model.clone());
                    let step = guard.len();
                    drop(guard);

                    let sse = if model == "free_route" {
                        sse_tool_call_response(
                            &format!("call_try_{step}"),
                            "report_task_done",
                            &format!(r#"{{"status":"completed","summary":"attempt {step}","changed_files":[]}}"#),
                        )
                    } else if step == 3 {
                        sse_tool_call_response(
                            "call_fix",
                            "safe_patch",
                            r#"{"edits":[{"path":"status.txt","old_str":"broken","new_str":"fixed"}]}"#,
                        )
                    } else {
                        sse_tool_call_response(
                            "call_finish",
                            "report_task_done",
                            r#"{"status":"completed","summary":"Fixed status.txt on escalated model","changed_files":["status.txt"]}"#,
                        )
                    };
                    ([("content-type", "text/event-stream")], sse).into_response()
                }),
            )
            .with_state(models_seen.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut opts = make_base_opts(dir.path().to_path_buf(), format!("http://{addr}/v1"));
        opts.acceptance_commands = vec!["grep -q fixed status.txt".into()];
        opts.max_acceptance_retries = 4;
        opts.escalate_model = Some("claude-sonnet".into());
        let report = execute_api_delegate(opts).await.expect("acceptance escalation ok");
        server.abort();

        assert_eq!(report.exit_code, EXIT_COMPLETED);
        assert_eq!(report.acceptance_passed, Some(true));
        assert_eq!(report.escalated_from.as_deref(), Some("free_route"));
        assert_eq!(report.api_model.as_deref(), Some("claude-sonnet"));
        assert_eq!(fs::read_to_string(dir.path().join("status.txt")).unwrap(), "fixed\n");
        let seen = models_seen.lock().unwrap();
        assert_eq!(
            seen.as_slice(),
            &["free_route", "free_route", "claude-sonnet", "claude-sonnet"]
        );
    }
}
