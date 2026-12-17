use std::time::Duration;

use rmcp::model::CallToolRequestParams;
use tokio_util::sync::CancellationToken;

use super::args::{BatchCancelArgs, BatchStatusArgs, BatchSubmitArgs, BatchWaitArgs};
use super::{TOOL_RESPONSE_BYTES, ToolOutput};
use crate::guard::truncate_utf8;
use crate::local_http::{get_json, post_json};
use crate::runtime_state::validate_batch_id;

const RESULT_PREVIEW_BYTES: usize = 64 * 1024;

pub(super) async fn call(
    port: Option<u16>,
    request: CallToolRequestParams,
    cancel: CancellationToken,
) -> ToolOutput {
    let Some(port) = port else {
        return failure(
            "batch orchestration is unavailable because this MCP server has no local gateway port configured",
        );
    };
    let result = match request.name.as_ref() {
        "batch_submit" => submit(port, super::arguments(request.arguments), cancel).await,
        "batch_status" => status(port, super::arguments(request.arguments), cancel).await,
        "batch_wait" => wait(port, super::arguments(request.arguments), cancel).await,
        "batch_cancel" => {
            let cancel_token = cancel.clone();
            cancel_batch(port, super::arguments(request.arguments), cancel_token).await
        }
        _ => return failure("unknown batch tool"),
    };
    match result {
        Ok(value) => ToolOutput::json(value.to_string()),
        Err(message) => failure(&message),
    }
}

fn failure(message: &str) -> ToolOutput {
    ToolOutput::json(serde_json::json!({"error": message}).to_string())
}

async fn with_cancel<T>(
    cancel: &CancellationToken,
    future: impl std::future::Future<Output = Result<T, crate::local_http::LocalHttpError>>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("execution was cancelled".to_owned()),
        result = future => result.map_err(|error| error.to_string()),
    }
}

async fn submit(
    port: u16,
    args: Result<BatchSubmitArgs, rmcp::ErrorData>,
    cancel: CancellationToken,
) -> Result<serde_json::Value, String> {
    let args = args.map_err(|error| error.message.to_string())?;
    let body = serde_json::json!({
        "manifest": args.manifest,
        "max_parallel": args.max_parallel,
        "base_ref": args.base_ref,
        "stop_on_error": args.stop_on_error,
        "cdp_port": args.cdp_port,
    });
    let mut value = with_cancel(
        &cancel,
        post_json::<serde_json::Value>(
            port,
            "/local/batches:submit",
            &body,
            Duration::from_secs(15),
        ),
    )
    .await?;
    if value.get("next_token").is_none()
        && let Some(token) = value.get("token").cloned()
    {
        value["next_token"] = token;
    }
    value["ok"] = true.into();
    value["message"] =
        "Batch accepted and queued. Use batch_wait with the returned batch_id.".into();
    Ok(value)
}

async fn status(
    port: u16,
    args: Result<BatchStatusArgs, rmcp::ErrorData>,
    cancel: CancellationToken,
) -> Result<serde_json::Value, String> {
    let args = args.map_err(|error| error.message.to_string())?;
    validate_batch_id(&args.batch_id)
        .map_err(|error| format!("invalid batch_id '{}': {error}", args.batch_id))?;
    snapshot(
        port,
        &args.batch_id,
        args.include_results.unwrap_or(true),
        &cancel,
    )
    .await
}

async fn wait(
    port: u16,
    args: Result<BatchWaitArgs, rmcp::ErrorData>,
    cancel: CancellationToken,
) -> Result<serde_json::Value, String> {
    let args = args.map_err(|error| error.message.to_string())?;
    validate_batch_id(&args.batch_id)
        .map_err(|error| format!("invalid batch_id '{}': {error}", args.batch_id))?;
    if let Some(token) = args.after_token.as_deref()
        && !token.is_empty()
        && !(token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(
            "after_token must be the 64-digit state token returned by batch_status or batch_wait"
                .into(),
        );
    }
    let timeout_ms = args.timeout_ms.unwrap_or(10_000).clamp(100, 14_000);
    let mut path = format!(
        "/local/batches/{}/wait?timeout_ms={timeout_ms}",
        args.batch_id
    );
    if let Some(token) = args
        .after_token
        .as_deref()
        .filter(|token| !token.is_empty())
    {
        path.push_str("&after_token=");
        path.push_str(token);
    }
    let raw = with_cancel(
        &cancel,
        get_json::<serde_json::Value>(
            port,
            &path,
            Duration::from_millis(timeout_ms.saturating_add(3_000)),
        ),
    )
    .await?;
    let checkpoint = raw
        .get("checkpoint")
        .cloned()
        .ok_or_else(|| "gateway batch wait response omitted the checkpoint".to_owned())?;
    let token = raw
        .get("token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "gateway batch wait response omitted its state token".to_owned())?
        .to_owned();
    let checkpoint_path = raw
        .get("checkpoint_path")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let mut result = enrich(port, &checkpoint, &token, true, &checkpoint_path, &cancel).await?;
    result["timed_out"] = raw
        .get("timed_out")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        .into();
    Ok(result)
}

async fn cancel_batch(
    port: u16,
    args: Result<BatchCancelArgs, rmcp::ErrorData>,
    cancel: CancellationToken,
) -> Result<serde_json::Value, String> {
    let args = args.map_err(|error| error.message.to_string())?;
    validate_batch_id(&args.batch_id)
        .map_err(|error| format!("invalid batch_id '{}': {error}", args.batch_id))?;
    let mut value = with_cancel(
        &cancel,
        post_json::<serde_json::Value>(
            port,
            &format!("/local/batches/{}/cancel", args.batch_id),
            &serde_json::json!({
                "abort_inflight": args.abort_inflight.unwrap_or(false),
            }),
            Duration::from_secs(15),
        ),
    )
    .await?;
    let snapshot = snapshot(port, &args.batch_id, true, &cancel).await?;
    value["batch"] = snapshot;
    value["ok"] = true.into();
    Ok(value)
}

async fn snapshot(
    port: u16,
    batch_id: &str,
    include_results: bool,
    cancel: &CancellationToken,
) -> Result<serde_json::Value, String> {
    let raw = with_cancel(
        cancel,
        get_json::<serde_json::Value>(
            port,
            &format!("/local/batches/{batch_id}/wait?timeout_ms=0"),
            Duration::from_secs(5),
        ),
    )
    .await?;
    let checkpoint = raw
        .get("checkpoint")
        .cloned()
        .ok_or_else(|| "gateway batch status response omitted the checkpoint".to_owned())?;
    let token = raw
        .get("token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "gateway batch status response omitted its state token".to_owned())?;
    let checkpoint_path = raw
        .get("checkpoint_path")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    enrich(
        port,
        &checkpoint,
        token,
        include_results,
        &checkpoint_path,
        cancel,
    )
    .await
}

async fn enrich(
    port: u16,
    checkpoint: &serde_json::Value,
    token: &str,
    include_results: bool,
    checkpoint_path: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<serde_json::Value, String> {
    let items = checkpoint
        .get("items")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut running = 0usize;
    let mut queued = 0usize;
    let mut paused = 0usize;
    let mut cancelled = 0usize;
    for item in &items {
        let status = item["status"].as_str().unwrap_or("");
        let exit_code = item["exit_code"].as_i64();
        if status == "skipped" {
            skipped += 1;
        } else if status == "cancelled" {
            cancelled += 1;
        } else if status == "paused" {
            paused += 1;
        } else if exit_code == Some(0) {
            succeeded += 1;
        } else if exit_code.is_some() {
            failed += 1;
        } else if matches!(status, "running" | "preparing" | "sending" | "sent") {
            running += 1;
        } else {
            queued += 1;
        }
    }
    let mut batch_metrics = crate::metrics::BatchMetrics::default();
    for item in &items {
        if let Some(metrics) = item.get("metrics")
            && let Ok(metrics) =
                serde_json::from_value::<crate::metrics::TaskMetrics>(metrics.clone())
        {
            batch_metrics.add(&metrics);
        }
    }
    let metrics = serde_json::to_value(batch_metrics).unwrap_or(serde_json::Value::Null);

    let mut results = Vec::new();
    let mut omitted = 0usize;
    let mut used_bytes = 0usize;
    let budget = TOOL_RESPONSE_BYTES
        .min(RESULT_PREVIEW_BYTES)
        .saturating_sub(4096);
    if include_results {
        let targets = items
            .iter()
            .filter(|item| !item["exit_code"].is_null())
            .collect::<Vec<_>>();
        for item in &items {
            if !item["exit_code"].is_null() && item["task_id"].as_str().is_none() {
                omitted += 1;
            }
        }
        let fetched = futures_util::future::join_all(targets.iter().map(|item| async {
            let task_id = item["task_id"].as_str();
            match task_id {
                Some(task_id) => Some(task_result(port, task_id, item, cancel).await),
                None => None,
            }
        }))
        .await;
        for result in fetched.into_iter().flatten() {
            let result = match result {
                Ok(result) => result,
                Err(_) => {
                    omitted += 1;
                    continue;
                }
            };
            let encoded = serde_json::to_vec(&result).unwrap_or_default().len();
            if !results.is_empty() && used_bytes.saturating_add(encoded) > budget {
                omitted += 1;
                continue;
            }
            used_bytes = used_bytes.saturating_add(encoded);
            results.push(result);
        }
    }
    let payload = serde_json::json!({
        "ok": true,
        "batch_id": checkpoint["batch_id"],
        "status": checkpoint["status"],
        "revision": checkpoint["revision"],
        "updated_at": checkpoint["updated_at"],
        "max_parallel": checkpoint["max_parallel"],
        "paused_reason": checkpoint["paused_reason"],
        "report_path": checkpoint["report_path"],
        "checkpoint_path": checkpoint_path,
        "metrics": metrics,
        "summary": {
            "total": items.len(),
            "succeeded": succeeded,
            "failed": failed,
            "skipped": skipped,
            "running": running,
            "queued": queued,
            "paused": paused,
            "cancelled": cancelled,
        },
        "items": items,
        "results": results,
        "results_omitted": omitted,
        "items_omitted": 0,
        "next_token": token,
    });
    Ok(trim_payload_to_budget(payload))
}

fn pop_array_element(payload: &mut serde_json::Value, key: &str) -> bool {
    payload
        .get_mut(key)
        .and_then(serde_json::Value::as_array_mut)
        .is_some_and(|items| items.pop().is_some())
}

fn bump_counter(payload: &mut serde_json::Value, key: &str) {
    let next = payload
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        .saturating_add(1);
    payload[key] = next.into();
}

fn trim_payload_to_budget(mut payload: serde_json::Value) -> serde_json::Value {
    let exceeds = |value: &serde_json::Value| {
        serde_json::to_vec(value).map_or(true, |encoded| encoded.len() > TOOL_RESPONSE_BYTES)
    };
    while exceeds(&payload) {
        if pop_array_element(&mut payload, "results") {
            bump_counter(&mut payload, "results_omitted");
            payload["truncated"] = true.into();
            continue;
        }
        if pop_array_element(&mut payload, "items") {
            bump_counter(&mut payload, "items_omitted");
            payload["truncated"] = true.into();
            continue;
        }
        let mut shortened = false;
        for key in ["paused_reason", "report_path", "checkpoint_path", "error"] {
            let Some(text) = payload.get(key).and_then(serde_json::Value::as_str) else {
                continue;
            };
            if text.len() > 256 {
                let clipped = truncate_utf8(text, 256, "…");
                payload[key] = clipped.into();
                shortened = true;
            }
        }
        if !shortened {
            break;
        }
    }
    if exceeds(&payload) {
        return serde_json::json!({
            "ok": false,
            "error": "batch response exceeds the configured tool byte budget",
            "summary": payload.get("summary").cloned().unwrap_or(serde_json::Value::Null),
            "checkpoint_path": payload
                .get("checkpoint_path")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        });
    }
    payload
}

async fn task_result(
    port: u16,
    task_id: &str,
    item: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<serde_json::Value, String> {
    let envelope = with_cancel(
        cancel,
        get_json::<serde_json::Value>(
            port,
            &format!("/local/tasks/{task_id}"),
            Duration::from_secs(3),
        ),
    )
    .await?;
    let report = envelope
        .get("delegate_report")
        .filter(|value| value.is_object())
        .or_else(|| {
            envelope
                .get("task")
                .and_then(|task| task.get("report"))
                .filter(|value| value.is_object())
        });
    let text = |key: &str, limit: usize| {
        report
            .and_then(|report| report.get(key))
            .and_then(serde_json::Value::as_str)
            .map(|value| truncate_utf8(value, limit, "…"))
            .map(serde_json::Value::String)
            .unwrap_or(serde_json::Value::Null)
    };
    let list = |key: &str| {
        report
            .and_then(|report| report.get(key))
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .take(16)
                    .filter_map(|value| value.as_str())
                    .map(|value| truncate_utf8(value, 512, "…"))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let isolation = report.and_then(|report| report.get("isolation"));
    Ok(serde_json::json!({
        "id": item["id"],
        "index": item["index"],
        "task_id": task_id,
        "status": item["status"],
        "exit_code": item["exit_code"],
        "exit_reason": item["exit_reason"],
        "summary": text("summary", 2048).as_str().map(str::to_owned).unwrap_or_else(|| {
            item["summary"].as_str().unwrap_or("").to_owned()
        }),
        "changed_files": list("changed_files"),
        "verification": text("verification", 2048),
        "blockers": list("blockers"),
        "risk_points": list("risk_points"),
        "artifacts": {
            "report_path": report.and_then(|r| r.get("report_path")).cloned().unwrap_or(serde_json::Value::Null),
            "isolation_branch": isolation.and_then(|i| i.get("isolation_branch")).cloned()
                .unwrap_or_else(|| item["isolation_branch"].clone()),
            "commit_sha": isolation.and_then(|i| i.get("commit_sha")).cloned()
                .unwrap_or_else(|| item["commit_sha"].clone()),
            "retained_worktree": isolation.and_then(|i| i.get("retained_worktree")).cloned()
                .unwrap_or_else(|| item["retained_worktree"].clone()),
        },
        "metrics": item["metrics"].as_object().map(|_| item["metrics"].clone())
            .or_else(|| report.and_then(|r| r.get("metrics")).cloned())
            .unwrap_or(serde_json::Value::Null),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn enrich_counts_cancelled_metrics_path_and_bounds_whole_payload() {
        let mut items = Vec::new();
        items.push(json!({
            "id": "cancelled",
            "index": 0,
            "status": "cancelled",
            "exit_code": null,
            "metrics": {
                "mcp_tool_calls": 1,
                "mcp_tool_time_ms": 10
            }
        }));
        for index in 1..300 {
            items.push(json!({
                "id": format!("task-{index}"),
                "index": index,
                "status": "completed",
                "exit_code": 0,
                "summary": "x".repeat(512),
                "metrics": {
                    "mcp_tool_calls": 1,
                    "mcp_tool_time_ms": 10,
                    "generation_ms": 5
                }
            }));
        }
        let checkpoint = json!({
            "batch_id": "batch_budget",
            "status": "completed",
            "revision": 3,
            "updated_at": "2026-12-16T00:00:00Z",
            "max_parallel": 4,
            "paused_reason": null,
            "report_path": "/tmp/report.json",
            "items": items
        });
        let checkpoint_path = json!("/tmp/batch_budget.json");
        let result = enrich(
            0,
            &checkpoint,
            &"a".repeat(64),
            false,
            &checkpoint_path,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let encoded = serde_json::to_vec(&result).unwrap();
        assert!(
            encoded.len() <= TOOL_RESPONSE_BYTES,
            "len={} budget={TOOL_RESPONSE_BYTES}",
            encoded.len()
        );
        assert_eq!(result["checkpoint_path"], checkpoint_path);
        assert_eq!(result["summary"]["total"], 300);
        assert_eq!(result["summary"]["cancelled"], 1);
        assert_eq!(result["summary"]["queued"], 0);
        assert_eq!(result["metrics"]["mcp_tool_calls"], 300);
        assert_eq!(result["metrics"]["mcp_tool_time_ms"], 3000);
        assert!(result["items_omitted"].as_u64().unwrap() > 0);
        assert!(result["items"].as_array().unwrap().len() < 300);
    }
}
