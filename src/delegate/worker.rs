use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use crate::gemini_dom::web_model_matches;
use crate::local_http::{LocalHttpError, get_json, post_json};
use crate::runtime_state::{normalize_model, validate_task_id};
use crate::task_bus::TaskStatus;

use super::report::emit_report;
use super::session::{TaskEnvelope, classify_http_error};
use super::watchdog::{PreparedDelegate, execute_prepared, prepare_delegate};
use super::{
    DelegateError, DelegateErrorKind, DelegateOptions, DelegateReport, EXIT_LOCAL_ERROR,
    EXIT_TIMED_OUT, MAX_COMPACT_REPORT_BYTES, OutputFormat, emit_error_json,
};

const MAX_WORKER_PACKET: usize = 2 * 1024 * 1024;

pub(super) async fn run_managed_foreground(
    opts: DelegateOptions,
) -> Result<DelegateReport, DelegateError> {
    let prepared = Box::pin(prepare_delegate(opts)).await?;
    Box::pin(finish(prepared)).await
}

pub(super) async fn run_managed(
    opts: DelegateOptions,
) -> Result<Option<DelegateReport>, DelegateError> {
    if !opts.detach {
        return Box::pin(run_managed_foreground(opts)).await.map(Some);
    }
    let prepared = Box::pin(prepare_delegate(opts)).await?;
    let id = &prepared.submitted.task_id;
    match spawn_worker(&prepared) {
        Ok(pid) => {
            let mut receipt = json!({"task_id": id, "status": "running", "worker_pid": pid, "session_url": prepared.session_url()});
            if receipt.to_string().len() >= prepared.opts.max_stdout_bytes {
                receipt.as_object_mut().unwrap().remove("session_url");
            }
            println!("{receipt}");
            Ok(None)
        }
        Err(error) => {
            let err = DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("cannot start delegate worker: {error}"),
            );
            let _ = Box::pin(finish_remote(prepared.opts.port, &failure_report(id, &err))).await;
            Err(err)
        }
    }
}

fn spawn_worker(prepared: &PreparedDelegate) -> io::Result<u32> {
    let packet = serde_json::to_vec(prepared)?;
    if packet.len() > MAX_WORKER_PACKET {
        return Err(io::Error::other(
            "delegate worker options exceed the local packet limit",
        ));
    }
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["delegate-worker", "--task-id", &prepared.submitted.task_id])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::Foundation::{
            HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};
        // A caller using Command::output waits for EOF. An inherited copy of
        // the dispatcher's pipe could keep the caller waiting until task exit.
        for handle in [
            io::stdin().as_raw_handle(),
            io::stdout().as_raw_handle(),
            io::stderr().as_raw_handle(),
        ] {
            if !handle.is_null()
                && handle != INVALID_HANDLE_VALUE
                && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        command.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Only the async-signal-safe setsid call runs before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    let mut child = command.spawn()?;
    let write = child
        .stdin
        .take()
        .expect("piped worker stdin")
        .write_all(&packet);
    if let Err(error) = write {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child.id())
}

pub async fn run_delegate_worker(id: &str) -> i32 {
    if validate_task_id(id).is_err() {
        return EXIT_LOCAL_ERROR;
    }
    let mut bytes = Vec::new();
    let worker_input = io::stdin()
        .lock()
        .take(MAX_WORKER_PACKET as u64 + 1)
        .read_to_end(&mut bytes);
    if worker_input.is_err() || bytes.len() > MAX_WORKER_PACKET {
        return EXIT_LOCAL_ERROR;
    }
    let Ok(prepared) = serde_json::from_slice::<PreparedDelegate>(&bytes) else {
        return EXIT_LOCAL_ERROR;
    };
    if prepared.submitted.task_id != id || prepared.opts.managed.is_none() {
        return EXIT_LOCAL_ERROR;
    }
    match Box::pin(finish(prepared)).await {
        Ok(report) => report.exit_code,
        Err(error) => error.kind.exit_code(),
    }
}

fn transient(error: &LocalHttpError) -> bool {
    matches!(
        error,
        LocalHttpError::Io(_)
            | LocalHttpError::Timeout(_)
            | LocalHttpError::HttpStatus {
                status: 500..=599,
                ..
            }
    )
}

async fn refresh_worker(port: u16, id: &str) -> Result<(), DelegateError> {
    let path = format!("/local/tasks/{id}/worker");
    let body = json!({"pid":std::process::id()});
    let mut result = post_json::<Value>(port, &path, &body, Duration::from_secs(4)).await;
    for delay in [250, 1000, 2000] {
        if !result.as_ref().err().is_some_and(transient) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(delay)).await;
        result = post_json(port, &path, &body, Duration::from_secs(4)).await;
    }
    result
        .map(drop)
        .map_err(|e| classify_http_error(&e, "managed worker heartbeat"))
}

async fn monitor_worker(port: u16, id: &str) -> DelegateError {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if let Err(error) = refresh_worker(port, id).await {
            return error;
        }
        if let Ok(env) =
            get_json::<TaskEnvelope>(port, &format!("/local/tasks/{id}"), Duration::from_secs(3))
                .await
            && matches!(
                env.task.status,
                TaskStatus::Cancelled | TaskStatus::TimedOut
            )
        {
            return DelegateError::new(
                DelegateErrorKind::LocalError,
                "managed worker cancelled by gateway",
            );
        }
    }
}

async fn finish(prepared: PreparedDelegate) -> Result<DelegateReport, DelegateError> {
    let port = prepared.opts.port;
    let id = prepared.submitted.task_id.clone();
    let override_path = prepared.opts.report_path.clone();
    refresh_worker(port, &id).await?;
    let mut execution = Box::pin(execute_prepared(prepared));
    let outcome = tokio::select! {
        result=&mut execution=>result,
        error=Box::pin(monitor_worker(port,&id))=>Err(error),
    };
    drop(execution);
    let mut report = match outcome {
        Ok(report) => report,
        Err(error) => failure_report(&id, &error),
    };
    report.report_copy_pending_since = override_path
        .as_ref()
        .map(|_| crate::runtime_state::unix_now());
    let mut report = Box::pin(finish_remote(port, &report)).await?;
    if let (Some(target), Some(source)) = (override_path, report.report_path.as_deref()) {
        let error = super::save_report_copy_result(std::path::Path::new(source), &target, None)
            .err()
            .map(|e| format!("could not copy the report to --report-path: {e}"));
        let path = format!("/local/tasks/{id}/report-copy");
        let payload = json!({"error":error});
        let mut result = post_json(port, &path, &payload, Duration::from_secs(5)).await;
        if result.as_ref().err().is_some_and(transient) {
            result = post_json(port, &path, &payload, Duration::from_secs(5)).await;
        }
        match result {
            Ok(saved) => report = saved,
            Err(e) => {
                report.report_copy_error =
                    Some(error.unwrap_or_else(|| {
                        format!("could not confirm report copy with gateway: {e}")
                    }))
            }
        }
    }
    Ok(report)
}

fn failure_report(id: &str, error: &DelegateError) -> DelegateReport {
    let status = if error.kind == DelegateErrorKind::RateLimited {
        TaskStatus::RateLimited
    } else {
        TaskStatus::Failed
    };
    DelegateReport {
        task_id: id.to_owned(),
        status,
        exit_code: error.kind.exit_code(),
        exit_reason: error.kind.reason().into(),
        summary: error.message.clone(),
        retry_after_sec: error.retry_after_sec,
        send_phase: error.send_phase.clone(),
        ..Default::default()
    }
}

async fn finish_remote(
    port: u16,
    report: &DelegateReport,
) -> Result<DelegateReport, DelegateError> {
    let path = format!("/local/tasks/{}/finish", report.task_id);
    let payload = serde_json::to_value(report)
        .map_err(|e| DelegateError::new(DelegateErrorKind::LocalError, e.to_string()))?;
    let mut result = post_json(port, &path, &payload, Duration::from_secs(120)).await;
    for delay in [250, 1000] {
        if !result.as_ref().err().is_some_and(transient) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(delay)).await;
        result = post_json(port, &path, &payload, Duration::from_secs(120)).await;
    }
    result.map_err(|e| classify_http_error(&e, "finalizing managed delegate"))
}

pub async fn run_wait(port: u16, id: &str, timeout: u64, format: OutputFormat) -> i32 {
    let result = async {
        validate_task_id(id)
            .map_err(|e| DelegateError::new(DelegateErrorKind::LocalError, e.to_string()))?;
        let deadline = Instant::now() + Duration::from_secs(timeout.clamp(1, 86400));
        let mut seq = 0;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(DelegateReport {
                    task_id: id.into(),
                    status: TaskStatus::TimedOut,
                    exit_code: EXIT_TIMED_OUT,
                    exit_reason: "wait_timeout".into(),
                    summary: "wait timed out; the delegated task may still be running".into(),
                    ..Default::default()
                });
            }
            let interval = remaining.min(Duration::from_secs(25));
            let url = format!(
                "/local/tasks/{id}/wait?after_seq={seq}&timeout_ms={}",
                interval.as_millis() as u64
            );
            let result =
                get_json::<TaskEnvelope>(port, &url, interval + Duration::from_secs(2)).await;
            let env = match result {
                Ok(env) => env,
                Err(LocalHttpError::Timeout(_) | LocalHttpError::Io(_))
                    if remaining > Duration::from_millis(500) =>
                {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    continue;
                }
                Err(err) => return Err(classify_http_error(&err, "waiting for delegated task")),
            };
            seq = env.seq;
            if let Some(mut report) = env.delegate_report {
                if let Some(since) = report.report_copy_pending_since {
                    if crate::runtime_state::unix_now().saturating_sub(since) < 15
                        && remaining > Duration::from_millis(300)
                    {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                    report.report_copy_error =
                        Some("Report copy outcome unconfirmed. Use the runtime report.".into());
                }
                return Ok(report);
            }
            if env.task.status.is_terminal() {
                if env.task.managed {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    continue;
                }
                let mut report = DelegateReport::from_task(&env.task);
                report.mcp_tool_calls = env.mcp_heartbeat.total_calls_for_task;
                report.metrics.mcp_tool_calls = report.mcp_tool_calls;
                report.metrics.mcp_tool_time_ms = env.mcp_heartbeat.total_tool_duration_ms;
                report.metrics.total_ms = report.duration_ms;
                return Ok(report);
            }
        }
    }
    .await;
    match result {
        Ok(report) => {
            emit_report(&report, format, MAX_COMPACT_REPORT_BYTES - 1);
            report.exit_code
        }
        Err(error) => {
            if format == OutputFormat::Json {
                println!("{}", emit_error_json(&error));
            } else {
                eprintln!("gemlatch wait: {}", error.message);
            }
            error.kind.exit_code()
        }
    }
}

pub(super) async fn filter_models(
    opts: &mut DelegateOptions,
    enabled: bool,
) -> Result<(), DelegateError> {
    if !enabled {
        return Ok(());
    }
    let cooldowns = get_json::<BTreeMap<String, u64>>(
        opts.port,
        "/local/models/cooldowns",
        Duration::from_secs(4),
    )
    .await
    .map_err(|e| classify_http_error(&e, "reading model cooldowns"))?;
    if let Some(retry) = cooldowns.get("*") {
        return Err(rate_limit_error(*retry));
    }
    if opts.web_model_candidates.is_empty() {
        return Ok(());
    }
    let mut earliest = None::<u64>;
    opts.web_model_candidates.retain(|candidate| {
        if let Some(retry) = model_retry(&cooldowns, candidate) {
            earliest = Some(earliest.map_or(retry, |prior| prior.min(retry)));
            false
        } else {
            true
        }
    });
    if opts.web_model_candidates.is_empty()
        && let Some(retry) = earliest
    {
        return Err(rate_limit_error(retry));
    }
    Ok(())
}

fn model_retry(cooldowns: &BTreeMap<String, u64>, model: &str) -> Option<u64> {
    let normalized = normalize_model(model);
    cooldowns
        .iter()
        .filter(|(label, _)| {
            **label == "*" || **label == normalized || web_model_matches(Some(label), &normalized)
        })
        .map(|(_, seconds)| *seconds)
        .max()
}

pub(super) async fn ensure_observed_model_ready(
    port: u16,
    model: &str,
) -> Result<(), DelegateError> {
    match get_json::<BTreeMap<String, u64>>(port, "/local/models/cooldowns", Duration::from_secs(4))
        .await
    {
        Ok(cooldowns) => {
            model_retry(&cooldowns, model).map_or(Ok(()), |retry| Err(rate_limit_error(retry)))
        }
        Err(LocalHttpError::HttpStatus { status: 404, .. }) => Ok(()),
        Err(error) => Err(classify_http_error(
            &error,
            "reading the selected model's cooldown",
        )),
    }
}

pub(super) fn rate_limit_error(seconds: u64) -> DelegateError {
    let mut error = DelegateError::new(
        DelegateErrorKind::RateLimited,
        format!("Gemini Web model is cooling down; retry after {seconds}s"),
    );
    error.retry_after_sec = Some(seconds);
    error
}
