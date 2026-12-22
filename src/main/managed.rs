use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use gemlatch::delegate::{
    BatchManifest, DelegateReport, EXIT_COMPLETED, EXIT_LOCAL_ERROR, prepare_batch_submission,
    worktree,
};
use gemlatch::guard::ExecutionGuard;
use gemlatch::redact::TextKind;
use gemlatch::runtime_state::{
    BatchCheckpoint, BatchSummary, Lease, RuntimeState, WorkerHealth, new_managed_id,
    process_identity, unix_now, validate_batch_id, worker_may_be_alive,
};
use gemlatch::sandbox::strip_verbatim_prefix;
use gemlatch::task_bus::{
    CancelTaskRequest, FinalizeTaskRequest, SubmitTaskRequest, TaskSnapshot, TaskStatus,
    TaskTemplate,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::server::{LocalAppState, WorkspaceManager, task_bus_status};
use gemlatch::git_diff::resolve_git_head;

type HttpError = (StatusCode, Json<Value>);
type HttpResult<T> = Result<T, HttpError>;

fn error(status: StatusCode, code: &str, message: impl std::fmt::Display) -> HttpError {
    (
        status,
        Json(json!({"error": code, "message": message.to_string()})),
    )
}

fn internal(message: impl std::fmt::Display) -> HttpError {
    error(StatusCode::INTERNAL_SERVER_ERROR, "runtime_error", message)
}

pub(super) fn workspace_conflict(message: impl std::fmt::Display) -> HttpError {
    error(StatusCode::CONFLICT, "workspace_conflict", message)
}

impl WorkspaceManager {
    fn is_legacy_lease(runtime: &RuntimeState, task_id: &str) -> std::io::Result<bool> {
        Ok(runtime
            .legacy_lease()?
            .is_some_and(|lease| lease.task_id == task_id))
    }

    fn save_lease(runtime: &RuntimeState, lease: &Lease, legacy: bool) -> std::io::Result<()> {
        if legacy {
            runtime.set_lease(lease)
        } else {
            runtime.set_lease_for(lease)
        }
    }

    fn save_worker_health(
        runtime: &RuntimeState,
        health: &WorkerHealth,
        legacy: bool,
    ) -> std::io::Result<()> {
        if legacy {
            runtime.set_worker_health(health)
        } else {
            runtime.set_worker_health_for(health)
        }
    }

    fn record_recovery_or_log(
        &self,
        runtime: &RuntimeState,
        task_id: Option<&str>,
        status: &str,
        reason: &str,
    ) {
        let current = self.current_tools();
        let reason = current.redactor().redact(TextKind::Source, reason);
        let result = match task_id {
            Some(id) => {
                if Self::is_legacy_lease(runtime, id).unwrap_or(false) {
                    runtime.record_recovery(Some(id), status, &reason)
                } else {
                    runtime.record_recovery_for(id, status, &reason)
                }
            }
            None => runtime.record_recovery(None, status, &reason),
        };
        if let Err(error) = result {
            let error = current
                .redactor()
                .redact(TextKind::Source, &error.to_string());
            eprintln!(
                "managed recovery diagnostic persistence failed for {}: {error}; status={status}; reason={reason}; worktree retained",
                task_id.unwrap_or("unknown task")
            );
        }
    }

    pub(super) fn all_managed_leases(&self) -> HttpResult<Vec<Lease>> {
        self.runtime
            .as_ref()
            .map_or(Ok(Vec::new()), |runtime| runtime.all_leases())
            .map_err(internal)
    }

    #[allow(dead_code)]
    pub(super) fn managed_lease(&self) -> HttpResult<Option<Lease>> {
        self.all_managed_leases()
            .map(|leases| leases.into_iter().next())
    }

    fn runtime(&self) -> HttpResult<&Arc<RuntimeState>> {
        self.runtime.as_ref().ok_or_else(|| {
            error(
                StatusCode::FORBIDDEN,
                "delegate_disabled",
                "managed tasks require --enable-delegate",
            )
        })
    }

    pub(super) async fn submit_task(&self, mut req: SubmitTaskRequest) -> HttpResult<Value> {
        let _switch = self.switch_lock.lock().await;
        let current = self.current_tools();
        let bus = current.task_bus().ok_or_else(|| {
            error(
                StatusCode::FORBIDDEN,
                "delegate_disabled",
                "restart with --enable-delegate",
            )
        })?;
        if let Some(expected) = &req.workspace_root
            && std::fs::canonicalize(expected).ok().as_deref() != Some(current.root())
        {
            return Err(workspace_conflict(
                "gateway workspace changed during delegate preflight",
            ));
        }
        let map_bus = |e: gemlatch::task_bus::TaskBusError| {
            // Keep the original task-bus error shape for callers.
            let text = current.redactor().redact(TextKind::Source, &e.to_string());
            (task_bus_status(&e), Json(json!({"error": text})))
        };

        if let Some(batch_id) = req.batch_id.as_deref() {
            let batch = self
                .runtime()?
                .batch_progress(batch_id)
                .map_err(internal)?
                .ok_or_else(|| workspace_conflict("batch checkpoint not found"))?;
            if batch.status != "running" || batch.paused_reason.is_some() {
                return Err(workspace_conflict(format!(
                    "batch '{batch_id}' is {}",
                    batch.status
                )));
            }
            if batch.max_parallel > 1 && !req.allow_concurrent {
                return Err(workspace_conflict(
                    "parallel batch requires a concurrent worker",
                ));
            }
        }
        if req.allow_concurrent {
            req.require_task_id = true;
            if req.force {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "force cannot be combined with allow_concurrent",
                ));
            }
            if let Some(runtime) = &self.runtime
                && runtime.legacy_lease().map_err(internal)?.is_some()
            {
                return Err(workspace_conflict(
                    "legacy single-task lease is active; wait for it to finish or recover before starting swarm mode",
                ));
            }
            if bus.active_task_count() >= gemlatch::task_bus::MAX_CONCURRENT_TASKS {
                return Err(workspace_conflict(format!(
                    "maximum concurrent tasks ({}) already active",
                    gemlatch::task_bus::MAX_CONCURRENT_TASKS
                )));
            }
            let is_read_only = req.template.is_some_and(TaskTemplate::is_read_only);
            if !is_read_only && !req.managed.as_ref().is_some_and(|m| m.isolate) {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "invalid_isolation",
                    "concurrent write tasks require an isolated worktree",
                ));
            }
            if req.lease_owner.is_some()
                && (req.template != Some(TaskTemplate::Review) || req.managed.is_some())
            {
                return Err(workspace_conflict(
                    "only a read-only review can use a task lease",
                ));
            }
            let Some(request) = req.managed.clone() else {
                let review_lease = if let Some(owner) = &req.lease_owner {
                    let primary = bus.get_task(owner).map_err(map_bus)?.task;
                    if primary.status != TaskStatus::Completed
                        || primary.batch_id != req.batch_id
                        || primary.batch_index != req.batch_index
                    {
                        return Err(workspace_conflict(
                            "review must match its completed primary task",
                        ));
                    }
                    Some(
                        self.runtime()?
                            .lease_for(owner)
                            .map_err(internal)?
                            .ok_or_else(|| {
                                workspace_conflict("review worktree is no longer leased")
                            })?,
                    )
                } else {
                    None
                };
                let root = review_lease
                    .as_ref()
                    .map_or(current.root(), |lease| lease.active_root.as_path());
                let mut tools = self
                    .build_tools(root)
                    .map_err(internal)?
                    .with_shell_exec(false);
                if let Some(isolation) = review_lease
                    .as_ref()
                    .and_then(|lease| lease.isolation.as_ref())
                {
                    tools = tools.with_isolation(
                        isolation.branch.clone(),
                        isolation.cargo_target_dir.clone(),
                    );
                }
                if req.base_head.is_none() {
                    req.base_head = resolve_git_head(root).await;
                }
                let record = bus
                    .submit_checked(req, tools.sandbox(), None, None, |record| {
                        tools.task_payload(record, false).map(drop)
                    })
                    .map_err(map_bus)?;
                let tools = tools.with_bound_task(record.task_id.clone());
                self.task_tools
                    .write()
                    .expect("task_tools lock")
                    .insert(record.task_id.clone(), Arc::new(tools));
                let mut response = json!({
                    "task_id": record.task_id,
                    "prompt_truncated_bytes": record.prompt_truncated_bytes,
                    "status": record.status,
                    "seq": record.seq,
                    "base_head": record.base_head,
                });
                if review_lease.is_some() {
                    let path = self
                        .runtime()?
                        .full_report_path(&record.task_id)
                        .map_err(internal)?;
                    response["report_path"] = json!(strip_verbatim_prefix(path));
                }
                return Ok(response);
            };

            let runtime = self.runtime()?;
            gemlatch::task_bus::TaskBus::validate_submission(&req).map_err(map_bus)?;
            let reports = Arc::clone(runtime);
            tokio::task::spawn_blocking(move || reports.ensure_report_capacity())
                .await
                .map_err(internal)?
                .map_err(internal)?;
            let id = new_managed_id();
            let lease = worktree::prepare(current.root(), &id, &request)
                .await
                .map_err(|e| error(StatusCode::BAD_REQUEST, "invalid_isolation", e))?;
            runtime.set_lease_for(&lease).map_err(internal)?;
            let mut created = false;
            let prepared = async {
                worktree::create(&lease, runtime).await.map_err(internal)?;
                created = true;
                worktree::validate_checkout(&lease).map_err(internal)?;
                self.claim_workspace(&lease.original_root).map_err(internal)?;
                self.claim_workspace(&lease.active_root).map_err(internal)?;
                let mut tools = self
                    .build_tools(&lease.active_root)
                    .map_err(internal)?
                    .with_bound_task(id.clone());
                if let Some(isolation) = &lease.isolation {
                    tools = tools.with_isolation(
                        isolation.branch.clone(),
                        isolation.cargo_target_dir.clone(),
                    );
                }
                if is_read_only {
                    tools = tools.with_shell_exec(false);
                }
                req.base_head = match &lease.isolation {
                    Some(isolation) => Some(isolation.base.clone()),
                    None => resolve_git_head(current.root()).await,
                };
                let sandbox = tools.sandbox();
                let branch = lease.isolation.as_ref().map(|iso| iso.branch.clone());
                let record = bus
                    .submit_checked(req, sandbox, Some(id.clone()), branch, |record| {
                        tools.task_payload(record, false).map(drop)
                    })
                    .map_err(map_bus)?;
                self.task_tools
                    .write()
                    .expect("task_tools lock")
                    .insert(id.clone(), Arc::new(tools));
                Ok(json!({
                    "task_id": record.task_id,
                    "prompt_truncated_bytes": record.prompt_truncated_bytes,
                    "status": record.status,
                    "seq": record.seq,
                    "base_head": record.base_head,
                    "report_path": strip_verbatim_prefix(runtime.full_report_path(&id).map_err(internal)?),
                    "root": strip_verbatim_prefix(&lease.active_root),
                    "isolation_branch": record.isolation_branch,
                }))
            }
            .await;
            if prepared.is_err() {
                if worktree::remove(&lease, runtime).await.is_ok() {
                    if created
                        && let Err(error) =
                            worktree::discard_unsubmitted_branch(&lease, runtime).await
                    {
                        eprintln!("isolation setup failed, branch retained: {error}");
                    }
                    runtime.clear_lease_for(&id).map_err(internal)?;
                    self.sync_workspace_locks().map_err(internal)?;
                } else {
                    let mut lease = lease;
                    lease.worker_pid = None;
                    lease.expires_at = gemlatch::clock::Utc::now();
                    runtime.set_lease_for(&lease).map_err(internal)?;
                }
            }
            return prepared;
        }

        let leases = self.all_managed_leases()?;
        match leases.as_slice() {
            [lease]
                if req.lease_owner.as_deref() == Some(&lease.task_id)
                    && req.template == Some(TaskTemplate::Review)
                    && req.managed.is_none()
                    && !req.force
                    && bus
                        .get_task(&lease.task_id)
                        .is_ok_and(|snapshot| snapshot.task.status == TaskStatus::Completed) => {}
            [lease, ..] => {
                return Err(workspace_conflict(format!(
                    "workspace is leased to task {}",
                    lease.task_id
                )));
            }
            [] if req.lease_owner.is_some() => {
                return Err(workspace_conflict("managed task lease is no longer active"));
            }
            [] => {}
        }
        let Some(request) = req.managed.clone() else {
            if req.base_head.is_none() {
                req.base_head = resolve_git_head(current.root()).await;
            }
            let runtime = req
                .lease_owner
                .as_ref()
                .map(|_| self.runtime())
                .transpose()?;
            let record = bus
                .submit_checked(req, current.sandbox(), None, None, |record| {
                    current.task_payload(record, false).map(drop)
                })
                .map_err(map_bus)?;
            let mut response = json!({
                "task_id": record.task_id,"prompt_truncated_bytes":record.prompt_truncated_bytes,
                "status": record.status,
                "seq": record.seq,
                "base_head": record.base_head,
            });
            if let Some(runtime) = runtime {
                // The review report must survive removal of the leased worktree.
                let path = runtime
                    .full_report_path(&record.task_id)
                    .map_err(internal)?;
                response["report_path"] = json!(strip_verbatim_prefix(path));
            }
            return Ok(response);
        };

        let runtime = self.runtime()?;
        let _mutation = current
            .mutation_lock()
            .try_lock()
            .map_err(|_| workspace_conflict("a workspace mutation is in progress"))?;
        if bus.in_flight_calls() != 0 || bus.active_task_id().is_some_and(|_| !req.force) {
            return Err(workspace_conflict(
                "a delegated task or tool call is in progress",
            ));
        }
        gemlatch::task_bus::TaskBus::validate_submission(&req).map_err(map_bus)?;
        let reports = Arc::clone(runtime);
        tokio::task::spawn_blocking(move || reports.ensure_report_capacity())
            .await
            .map_err(internal)?
            .map_err(internal)?;
        let id = new_managed_id();
        let lease = worktree::prepare(current.root(), &id, &request)
            .await
            .map_err(|e| error(StatusCode::BAD_REQUEST, "invalid_isolation", e))?;
        runtime.set_lease(&lease).map_err(internal)?;
        let mut created = false;
        let prepared = async {
            worktree::create(&lease, runtime).await.map_err(internal)?;
            created=true;
            worktree::validate_checkout(&lease).map_err(internal)?;
            self.claim_workspace(&lease.original_root).map_err(internal)?;
            self.claim_workspace(&lease.active_root).map_err(internal)?;
            let tools = match &lease.isolation {
                Some(isolation) => Some(
                    self.build_tools(&lease.active_root).map_err(internal)?
                        .with_isolation(isolation.branch.clone(), isolation.cargo_target_dir.clone()),
                ),
                None => None,
            };
            req.base_head=match &lease.isolation{Some(isolation)=>Some(isolation.base.clone()),None=>resolve_git_head(current.root()).await};
            let sandbox = tools.as_ref().map_or(current.sandbox(), |tools| tools.sandbox());
            let branch = lease.isolation.as_ref().map(|isolation| isolation.branch.clone());
            let record = bus.submit_checked(req, sandbox, Some(id.clone()), branch,|record|current.task_payload(record,false).map(drop)).map_err(map_bus)?;
            if let Some(tools) = tools {
                self.replace_tools(tools);
            }
            Ok(json!({
                "task_id": record.task_id,"prompt_truncated_bytes":record.prompt_truncated_bytes, "status": record.status, "seq": record.seq, "base_head": record.base_head,
                "report_path": strip_verbatim_prefix(runtime.full_report_path(&id).map_err(internal)?),
                "root": strip_verbatim_prefix(&lease.active_root),
                "isolation_branch": record.isolation_branch,
            }))
        }.await;
        if prepared.is_err() {
            // Keep the lease on disk if Git is temporarily unable to remove
            // the checkout. The recovery loop will retry once it expires.
            if worktree::remove(&lease, runtime).await.is_ok() {
                if created
                    && let Err(error) = worktree::discard_unsubmitted_branch(&lease, runtime).await
                {
                    eprintln!("isolation setup failed, branch retained: {error}");
                }
                runtime.clear_lease().map_err(internal)?;
                self.sync_workspace_locks().map_err(internal)?;
            } else {
                let mut lease = lease;
                lease.worker_pid = None;
                lease.expires_at = gemlatch::clock::Utc::now();
                runtime.set_lease(&lease).map_err(internal)?;
            }
        }
        prepared
    }

    pub(super) fn task_response(
        &self,
        snapshot: TaskSnapshot,
        ledger_summary: String,
    ) -> HttpResult<Value> {
        let report = if snapshot.task.managed && snapshot.task.status.is_terminal() {
            let saved = self
                .runtime()?
                .completed_report(&snapshot.task.task_id)
                .map_err(internal)?;
            let cleanup_pending = self
                .runtime()?
                .lease_for(&snapshot.task.task_id)
                .map_err(internal)?
                .is_some();
            saved.filter(|report| {
                !cleanup_pending
                    || report
                        .isolation
                        .as_ref()
                        .is_some_and(|i| i.retained_worktree.is_some())
            })
        } else {
            None
        };
        Ok(json!({
            "task": snapshot.task, "mcp_heartbeat": snapshot.mcp_heartbeat,
            "seq": snapshot.seq, "ledger_summary": ledger_summary, "delegate_report": report
        }))
    }

    pub(super) async fn resume_managed_workspace(&self) -> super::AppResult<()> {
        let Some(runtime) = &self.runtime else {
            return Ok(());
        };
        let bus = self.current_tools().task_bus();
        for lease in runtime.all_leases()? {
            self.claim_workspace(&lease.original_root)?;
            if lease.active_root.is_dir() {
                self.claim_workspace(&lease.active_root)?;
            }
            if Self::is_legacy_lease(runtime, &lease.task_id)? {
                let (root, isolation) =
                    if lease.active_root.is_dir() && !self.recovery_needed(&lease)? {
                        (&lease.active_root, lease.isolation.as_ref())
                    } else {
                        (&lease.original_root, None)
                    };
                let mut tools = self.build_tools(root)?;
                if let Some(isolation) = isolation {
                    tools = tools.with_isolation(
                        isolation.branch.clone(),
                        isolation.cargo_target_dir.clone(),
                    );
                }
                self.replace_tools(tools);
            } else if lease.active_root.is_dir() && !self.recovery_needed(&lease)? {
                let mut tools = self
                    .build_tools(&lease.active_root)?
                    .with_bound_task(lease.task_id.clone());
                if let Some(isolation) = &lease.isolation {
                    tools = tools.with_isolation(
                        isolation.branch.clone(),
                        isolation.cargo_target_dir.clone(),
                    );
                }
                if bus
                    .as_ref()
                    .and_then(|b| b.get_task(&lease.task_id).ok())
                    .is_some_and(|s| s.task.template.is_some_and(TaskTemplate::is_read_only))
                {
                    tools = tools.with_shell_exec(false);
                }
                self.task_tools
                    .write()
                    .expect("task_tools lock")
                    .insert(lease.task_id.clone(), Arc::new(tools));
            }
        }
        Ok(())
    }

    pub(super) fn monitor_managed_tasks(
        self: &Arc<Self>,
        guard: ExecutionGuard,
        shutdown: CancellationToken,
    ) {
        if self.runtime.is_none() {
            return;
        }
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(2));
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = timer.tick() => {
                        let _switch = manager.switch_lock.lock().await;
                        let Some(runtime) = &manager.runtime else { continue; };
                        let leases = match runtime.all_leases() {
                            Ok(leases) => leases,
                            Err(error) => {
                                manager.record_recovery_or_log(runtime, None, "blocked", &error.to_string());
                                continue;
                            }
                        };
                        for lease in leases {
                            match runtime.recovery_diagnostic_for(&lease.task_id) {
                                Ok(Some(record)) if record.next_retry_unix > unix_now() => continue,
                                Err(error) => {
                                    eprintln!(
                                        "managed recovery record unreadable for {}; preserved for inspection: {error}",
                                        lease.task_id
                                    );
                                    continue;
                                }
                                _ => {}
                            }
                            match manager.recovery_needed(&lease) {
                                Ok(false) => continue,
                                Err(error) => {
                                    manager.record_recovery_or_log(runtime, Some(&lease.task_id), "blocked", &error.to_string());
                                    continue;
                                }
                                Ok(true) => {}
                            }
                            guard.cancel_task(&lease.task_id);
                            let legacy = Self::is_legacy_lease(runtime, &lease.task_id).unwrap_or(false);
                            let cancellation = runtime.worker_health_for(&lease.task_id).and_then(|health| {
                                if let Some(mut health) = health {
                                    health.cancellation_unix.get_or_insert(unix_now());
                                    Self::save_worker_health(runtime, &health, legacy)?;
                                }
                                Ok(())
                            });
                            if let Err(error) = cancellation {
                                manager.record_recovery_or_log(
                                    runtime,
                                    Some(&lease.task_id),
                                    "blocked",
                                    &format!("cannot persist worker cancellation: {error}"),
                                );
                                continue;
                            }
                            let current = manager.current_tools();
                            if let Some(bus) = current.task_bus() {
                                if let Ok(snap) = bus.get_task(&lease.task_id)
                                    && !snap.task.status.is_terminal()
                                    && let Err(error) = bus.finalize_task(
                                        &lease.task_id,
                                        FinalizeTaskRequest {
                                            status: TaskStatus::TimedOut,
                                            summary: Some("managed execution deadline or worker health failed".into()),
                                            changed_files: vec![],
                                            verification: None,
                                            blockers: vec![],
                                            questions: vec![],
                                            risk_points: vec![],
                                            abort_inflight: true,
                                            approval_card: false,
                                            actual_model: None,
                                            error_code: Some("timed_out".into()),
                                            duration_ms: None,
                                            approval_tool: None,
                                        },
                                    )
                                {
                                    manager.record_recovery_or_log(
                                        runtime,
                                        Some(&lease.task_id),
                                        "blocked",
                                        &format!("cannot persist task cancellation: {error}"),
                                    );
                                    continue;
                                }
                                if bus.in_flight_calls_for_task(&lease.task_id) > 0 {
                                    manager.record_recovery_or_log(
                                        runtime,
                                        Some(&lease.task_id),
                                        "cancelling",
                                        "waiting for in-flight tools to exit; worktree retained",
                                    );
                                    continue;
                                }
                            }
                            // Never clean a worktree while an identifiable worker may still own it.
                            let identity = runtime
                                .worker_health_for(&lease.task_id)
                                .ok()
                                .flatten()
                                .and_then(|h| h.process_identity);
                            if lease.worker_pid.is_some_and(|pid| worker_may_be_alive(pid, identity.as_deref())) {
                                manager.record_recovery_or_log(
                                    runtime,
                                    Some(&lease.task_id),
                                    "blocked",
                                    "worker did not exit after cancellation; stop the recorded worker, then recovery will retry; worktree retained",
                                );
                                continue;
                            }
                            match tokio::time::timeout(Duration::from_secs(120), manager.recover(&lease)).await {
                                Ok(Ok(())) => {}
                                Ok(Err((_, body))) => {
                                    manager.record_recovery_or_log(runtime, Some(&lease.task_id), "blocked", &body.0.to_string());
                                }
                                Err(_) => {
                                    manager.record_recovery_or_log(
                                        runtime,
                                        Some(&lease.task_id),
                                        "blocked",
                                        "recovery exceeded 120 seconds; preserved for retry",
                                    );
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    fn recovery_needed(&self, lease: &Lease) -> std::io::Result<bool> {
        if lease.orphaned() {
            return Ok(true);
        }
        let runtime = self.runtime.as_ref().expect("managed runtime");
        let Some(mut health) = runtime
            .worker_health_for(&lease.task_id)?
            .filter(|h| h.task_id == lease.task_id)
        else {
            // Legacy workers have a hard deadline, never an indefinite PID-only lease.
            return Ok(lease.expires_at <= gemlatch::clock::Utc::now());
        };
        let previous = health.clone();
        let now = unix_now();
        if let Some(pid) = lease.worker_pid
            && health.process_identity.is_some()
            && process_identity(pid)
                .is_some_and(|current| health.process_identity.as_deref() != Some(current.as_str()))
        {
            return Ok(true);
        }
        let snapshot = self
            .current_tools()
            .task_bus()
            .and_then(|b| b.get_task(&lease.task_id).ok());
        let accepting = snapshot
            .as_ref()
            .is_some_and(|s| s.mcp_heartbeat.acceptance_in_flight > 0);
        let phase = if accepting { "acceptance" } else { "executing" };
        if health.phase != phase {
            health.phase = phase.into();
            health.phase_started_unix = now;
        }
        if let Some(snapshot) = &snapshot {
            if snapshot.seq != health.progress_seq
                || snapshot.mcp_heartbeat.completed_calls != health.completed_calls
            {
                health.progress_seq = snapshot.seq;
                health.completed_calls = snapshot.mcp_heartbeat.completed_calls;
                health.progress_unix = now;
            }
            if accepting {
                health.phase_started_unix = snapshot.mcp_heartbeat.acceptance_started_unix;
            }
        }
        if health != previous {
            let legacy = Self::is_legacy_lease(runtime, &lease.task_id)?;
            Self::save_worker_health(runtime, &health, legacy)?;
        }
        let stale_heartbeat = now.saturating_sub(health.heartbeat_unix) > 30;
        let stalled = now.saturating_sub(health.progress_unix) > 900;
        let expired = if accepting {
            let allowance = snapshot
                .as_ref()
                .map_or(600, |s| {
                    s.task
                        .acceptance_timeout_sec
                        .saturating_mul(s.task.acceptance_commands.len().clamp(1, 16) as u64)
                })
                .min(3600)
                .saturating_add(30);
            let overdue_seconds = (gemlatch::clock::Utc::now() - lease.expires_at)
                .num_milliseconds()
                .max(0) as u64
                / 1000;
            let started_before_deadline =
                health.phase_started_unix <= now.saturating_sub(overdue_seconds);
            !started_before_deadline || now.saturating_sub(health.phase_started_unix) > allowance
        } else {
            lease.expires_at <= gemlatch::clock::Utc::now() || stalled
        };
        Ok(expired || stale_heartbeat || health.cancellation_unix.is_some())
    }

    async fn recover(&self, lease: &Lease) -> HttpResult<()> {
        let runtime = self.runtime()?;
        let current = self.current_tools();
        let bus = current
            .task_bus()
            .ok_or_else(|| internal("task bus is unavailable"))?;
        if let Some(saved) = runtime.completed_report(&lease.task_id).map_err(internal)? {
            if saved
                .isolation
                .as_ref()
                .is_some_and(|i| i.retained_worktree.is_some())
            {
                self.finish(lease, saved).await?;
                return Ok(());
            }
            return self.release(lease, runtime).await;
        }
        let snapshot = match bus.get_task(&lease.task_id) {
            Ok(snapshot) => bus.public_snapshot(snapshot),
            Err(gemlatch::task_bus::TaskBusError::NotFound(_)) => {
                return self.release(lease, runtime).await;
            }
            Err(error) => return Err(internal(error)),
        };
        let mut report = DelegateReport::from_task(&snapshot.task);
        if !report.status.is_terminal() {
            report.status = TaskStatus::TimedOut;
            report.summary =
                "The gateway recovered the managed task lease with no active worker.".into();
        }
        report.partial_output = true;
        report.worker_error =
            Some("Worker report missing. Recovered from the saved task record.".into());
        self.finish(lease, report).await?;
        Ok(())
    }

    fn restore_current_if_leased(&self, lease: &Lease) -> HttpResult<()> {
        let current_root = self.current_tools().root().to_path_buf();
        let active_matches = current_root == lease.active_root
            || std::fs::canonicalize(&lease.active_root)
                .ok()
                .is_some_and(|p| p == current_root);
        let original_matches = current_root == lease.original_root
            || std::fs::canonicalize(&lease.original_root)
                .ok()
                .is_some_and(|p| p == current_root);
        if active_matches && !original_matches {
            let tools = self.build_tools(&lease.original_root).map_err(internal)?;
            self.replace_tools(tools);
        }
        Ok(())
    }

    async fn finish(
        &self,
        lease: &Lease,
        mut report: DelegateReport,
    ) -> HttpResult<DelegateReport> {
        let runtime = self.runtime()?;
        let current = self.current_tools();
        let bus = current
            .task_bus()
            .ok_or_else(|| internal("task bus is unavailable"))?;
        let lock_tools = self
            .task_tools
            .read()
            .expect("task_tools lock")
            .get(&lease.task_id)
            .cloned()
            .unwrap_or_else(|| current.clone());
        let _mutation = lock_tools.mutation_lock().lock().await;
        let mut value = serde_json::to_value(&report).map_err(internal)?;
        // Preserve identifiers used by the runtime protocol.
        for field in [
            "summary",
            "worker_error",
            "report_copy_error",
            "changed_files",
            "git_diff_stat",
            "acceptance_summary",
            "blockers",
            "questions",
            "risk_points",
            "review",
            "web_reply_excerpt",
            "action_required",
        ] {
            if let Some(field) = value.get_mut(field) {
                current.redactor().redact_value(field);
            }
        }
        report = serde_json::from_value(value).map_err(internal)?;
        if !report.status.is_terminal() {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "invalid_status",
                "terminal report required",
            ));
        }
        let snapshot = bus.get_task(&lease.task_id).map_err(internal)?;
        let telemetry_error_code = (report.status != TaskStatus::Completed)
            .then(|| report.exit_reason.clone())
            .filter(|code| !code.is_empty());
        let telemetry_duration_ms = (report.duration_ms > 0).then_some(report.duration_ms);
        let task = if snapshot.task.status.is_terminal() {
            let _ = bus.record_telemetry(
                &lease.task_id,
                report.web_model.clone(),
                telemetry_error_code,
                telemetry_duration_ms,
                None,
            );
            let latest = bus.get_task(&lease.task_id).unwrap_or(snapshot);
            bus.public_snapshot(latest).task
        } else {
            bus.finalize_task(
                &lease.task_id,
                FinalizeTaskRequest {
                    status: report.status,
                    summary: Some(report.summary.clone()),
                    changed_files: report.changed_files.clone(),
                    verification: None,
                    blockers: report.blockers.clone(),
                    questions: report.questions.clone(),
                    risk_points: report.risk_points.clone(),
                    abort_inflight: false,
                    approval_card: false,
                    actual_model: report.web_model.clone(),
                    error_code: telemetry_error_code,
                    duration_ms: telemetry_duration_ms,
                    approval_tool: None,
                },
            )
            .map_err(internal)?;
            bus.public_snapshot(bus.get_task(&lease.task_id).map_err(internal)?)
                .task
        };
        report.reconcile_task(&task);
        let success = report.status == TaskStatus::Completed && report.exit_code == EXIT_COMPLETED;
        report.isolation = worktree::collect(lease, runtime, success, current.redactor())
            .await
            .map_err(internal)?;
        if let Some(isolation) = &report.isolation
            && (isolation.retained_worktree.is_some() || isolation.preservation_error.is_some())
        {
            report.partial_output = true;
            if report.exit_code == EXIT_COMPLETED {
                report.exit_code = EXIT_LOCAL_ERROR;
                report.exit_reason = "delivery_incomplete".into();
            }
            report.action_required=Some("Delivery incomplete. Inspect preservation_error and the retained worktree before recovery.".into());
        }
        if report.report_copy_pending_since.is_some() {
            report.report_copy_pending_since = Some(unix_now());
        }
        let full_path = runtime.full_report_path(&lease.task_id).map_err(internal)?;
        gemlatch::delegate::update_managed_full_report(&full_path, &report).map_err(internal)?;
        report.report_path = Some(strip_verbatim_prefix(&full_path).display().to_string());
        report = runtime.set_completed_report(&report).map_err(internal)?;
        if report
            .isolation
            .as_ref()
            .is_some_and(|i| i.retained_worktree.is_some())
        {
            let reason = "artifact preservation incomplete; worktree retained; inspect report and retry recovery";
            if Self::is_legacy_lease(runtime, &lease.task_id).unwrap_or(false) {
                runtime
                    .record_recovery(Some(&lease.task_id), "blocked", reason)
                    .map_err(internal)?;
            } else {
                runtime
                    .record_recovery_for(&lease.task_id, "blocked", reason)
                    .map_err(internal)?;
            }
            if let Some(removed) = self
                .task_tools
                .write()
                .expect("task_tools lock")
                .remove(&lease.task_id)
            {
                removed.retire();
            }
            self.restore_current_if_leased(lease)?;
        } else {
            self.release(lease, runtime).await?;
        }
        Ok(report)
    }

    async fn release(&self, lease: &Lease, runtime: &RuntimeState) -> HttpResult<()> {
        if let Some(removed) = self
            .task_tools
            .write()
            .expect("task_tools lock")
            .remove(&lease.task_id)
        {
            removed.retire();
        }
        self.restore_current_if_leased(lease)?;
        if runtime
            .completed_report(&lease.task_id)
            .map_err(internal)?
            .is_some_and(|report| {
                report
                    .isolation
                    .as_ref()
                    .is_some_and(|i| i.retained_worktree.is_some())
            })
        {
            return Err(workspace_conflict(
                "recovery artifact is incomplete; worktree retained",
            ));
        }
        worktree::remove(lease, runtime).await.map_err(internal)?;
        runtime.clear_lease_for(&lease.task_id).map_err(internal)?;
        self.sync_workspace_locks().map_err(internal)?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct WorkerRequest {
    pid: u32,
}

#[derive(Deserialize)]
struct CopyResult {
    error: Option<String>,
}

#[derive(Deserialize)]
struct CooldownRequest {
    model: String,
    retry_after_sec: u64,
}

#[derive(Debug, Default, Deserialize)]
struct BatchItemPatchRequest {
    index: usize,
    #[serde(default)]
    check_review_dispatch: bool,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    target_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    send_phase: Option<String>,
    #[serde(default)]
    worker_pid: Option<u32>,
    #[serde(default)]
    process_identity: Option<String>,
}

fn send_phase_rank(phase: &str) -> u8 {
    match phase {
        "" | "not_sent" => 0,
        "sending" => 1,
        "sent" => 2,
        "send_state_unknown" => 3,
        _ => 1,
    }
}

#[derive(Deserialize)]
struct BatchQuery {
    #[serde(default)]
    summary: bool,
    #[serde(default)]
    progress: bool,
}

#[derive(Deserialize)]
struct BatchSubmitRequest {
    manifest: BatchManifest,
    #[serde(default)]
    max_parallel: Option<usize>,
    #[serde(default)]
    base_ref: Option<String>,
    #[serde(default)]
    stop_on_error: Option<bool>,
    #[serde(default)]
    cdp_port: Option<u16>,
}

#[derive(Deserialize)]
struct BatchWaitQuery {
    #[serde(default)]
    after_token: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

fn spawn_batch_scheduler(
    batch_id: &str,
    gateway_port: u16,
    cdp_port: u16,
    log_path: &std::path::Path,
) -> std::io::Result<std::process::Child> {
    use std::process::{Command, Stdio};

    let log_file = std::fs::File::create(log_path)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([
            "delegate-batch",
            "--resume",
            batch_id,
            "--port",
            &gateway_port.to_string(),
            "--cdp-port",
            &cdp_port.to_string(),
            "--max-stdout-bytes",
            "65536",
            "--format",
            "json",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    command.spawn()
}

pub(super) async fn monitor_batch_scheduler(
    mut child: std::process::Child,
    runtime: Arc<RuntimeState>,
    batch_id: String,
    log_path: std::path::PathBuf,
) {
    let wait_result = tokio::task::spawn_blocking(move || child.wait()).await;
    let reason = match wait_result {
        Ok(Ok(status)) if status.success() => {
            "scheduler exited before completing the batch".to_owned()
        }
        Ok(Ok(status)) => format!("scheduler exited with {status}"),
        Ok(Err(error)) => format!("failed to wait for scheduler: {error}"),
        Err(error) => format!("scheduler wait task failed: {error}"),
    };
    let _update = runtime.batch_update.lock().await;
    let Ok(Some(mut checkpoint)) = runtime.batch_progress(&batch_id) else {
        return;
    };
    if !matches!(checkpoint.status.as_str(), "queued" | "running") {
        return;
    }
    checkpoint.status = "failed".into();
    checkpoint.paused_reason = Some(format!(
        "{reason}; scheduler stderr: {}",
        log_path.display()
    ));
    checkpoint.updated_at = gemlatch::clock::Utc::now().to_rfc3339();
    checkpoint.revision = checkpoint.revision.saturating_add(1);
    let _ = runtime.set_batch_checkpoint(&checkpoint);
}

fn valid_batch_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn routes() -> Router<LocalAppState> {
    Router::new()
        .route(
            "/local/models/cooldowns",
            get(|State(state): State<LocalAppState>| async move {
                state
                    .manager
                    .runtime()?
                    .cooldowns()
                    .map(Json)
                    .map_err(internal)
            })
            .post(
                |State(state): State<LocalAppState>, Json(req): Json<CooldownRequest>| async move {
                    let model = state
                        .manager
                        .current_tools()
                        .redactor()
                        .redact(TextKind::Source, &req.model);
                    state
                        .manager
                        .runtime()?
                        .record_cooldown(&model, req.retry_after_sec)
                        .map_err(internal)?;
                    Ok::<_, HttpError>(Json(json!({"recorded": true})))
                },
            ),
        )
        .route(
            "/local/tasks/{id}/worker",
            post(
                |State(state): State<LocalAppState>,
                 AxumPath(id): AxumPath<String>,
                 Json(req): Json<WorkerRequest>| async move {
                    let _switch = state.manager.switch_lock.lock().await;
                    let runtime = state.manager.runtime()?;
                    let mut lease = runtime
                        .lease_for(&id)
                        .map_err(internal)?
                        .ok_or_else(|| workspace_conflict("task lease is no longer active"))?;
                    if req.pid == 0 || lease.worker_pid.is_some_and(|pid| pid != req.pid) {
                        return Err(workspace_conflict("task already has a worker"));
                    }
                    let legacy =
                        WorkspaceManager::is_legacy_lease(runtime, &id).map_err(internal)?;
                    let now = unix_now();
                    let mut health = runtime
                        .worker_health_for(&id)
                        .map_err(internal)?
                        .filter(|h| h.task_id == id)
                        .unwrap_or(WorkerHealth {
                            task_id: id.clone(),
                            process_identity: process_identity(req.pid),
                            heartbeat_unix: now,
                            progress_unix: now,
                            phase: "executing".into(),
                            phase_started_unix: now,
                            ..Default::default()
                        });
                    if health.process_identity.is_some()
                        && health.process_identity != process_identity(req.pid)
                    {
                        return Err(workspace_conflict("worker process identity changed"));
                    }
                    health.heartbeat_unix = now;
                    WorkspaceManager::save_worker_health(runtime, &health, legacy)
                        .map_err(internal)?;
                    if lease.worker_pid.is_none() {
                        lease.worker_pid = Some(req.pid);
                        WorkspaceManager::save_lease(runtime, &lease, legacy).map_err(internal)?;
                    }
                    Ok(Json(json!({"task_id": id, "worker_pid": req.pid})))
                },
            ),
        )
        .route(
            "/local/tasks/{id}/recover",
            post(
                |State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>| async move {
                    let _switch = state.manager.switch_lock.lock().await;
                    let runtime = state.manager.runtime()?;
                    let lease = runtime
                        .lease_for(&id)
                        .map_err(internal)?
                        .ok_or_else(|| workspace_conflict("no retained lease for this task"))?;
                    let identity = runtime
                        .worker_health_for(&id)
                        .map_err(internal)?
                        .and_then(|h| h.process_identity);
                    if lease
                        .worker_pid
                        .is_some_and(|pid| worker_may_be_alive(pid, identity.as_deref()))
                    {
                        return Err(workspace_conflict(
                            "recorded worker must exit before recovery",
                        ));
                    }
                    if state
                        .manager
                        .current_tools()
                        .task_bus()
                        .is_some_and(|b| b.in_flight_calls_for_task(&id) != 0)
                    {
                        return Err(workspace_conflict(
                            "wait for in-flight calls to exit before recovery",
                        ));
                    }
                    if let Some(saved) = runtime.completed_report(&id).map_err(internal)? {
                        state.manager.finish(&lease, saved).await.map(Json)
                    } else {
                        state.manager.recover(&lease).await?;
                        let report = runtime
                            .completed_report(&id)
                            .map_err(internal)?
                            .ok_or_else(|| internal("recovery has no task report"))?;
                        Ok(Json(report))
                    }
                },
            ),
        )
        .route(
            "/local/tasks/{id}/report-copy",
            post(
                |State(state): State<LocalAppState>,
                 AxumPath(id): AxumPath<String>,
                 Json(result): Json<CopyResult>| async move {
                    let _switch = state.manager.switch_lock.lock().await;
                    let runtime = state.manager.runtime()?;
                    let mut report = runtime
                        .completed_report(&id)
                        .map_err(internal)?
                        .ok_or_else(|| workspace_conflict("no completed report"))?;
                    if report.report_copy_pending_since.take().is_some() {
                        report.report_copy_error = result.error.map(|reason| {
                            state.manager.current_tools().redactor().redact(
                                TextKind::Source,
                                &gemlatch::guard::truncate_utf8(&reason, 1024, "..."),
                            )
                        });
                        let path = runtime.full_report_path(&id).map_err(internal)?;
                        gemlatch::delegate::save_report_copy_result(
                            &path,
                            &path,
                            report.report_copy_error.clone(),
                        )
                        .map_err(internal)?;
                        report = runtime.set_completed_report(&report).map_err(internal)?;
                    }
                    Ok::<_, HttpError>(Json(report))
                },
            ),
        )
        .route(
            "/local/tasks/{id}/finish",
            post(
                |State(state): State<LocalAppState>,
                 AxumPath(id): AxumPath<String>,
                 Json(report): Json<DelegateReport>| async move {
                    let _switch = state.manager.switch_lock.lock().await;
                    if report.task_id != id {
                        return Err(error(
                            StatusCode::BAD_REQUEST,
                            "invalid_task_id",
                            "report task ID does not match the URL",
                        ));
                    }
                    let runtime = state.manager.runtime()?;
                    if let Some(saved) = runtime.completed_report(&id).map_err(internal)? {
                        if let Some(lease) = runtime.lease_for(&id).map_err(internal)?
                            && !saved
                                .isolation
                                .as_ref()
                                .is_some_and(|i| i.retained_worktree.is_some())
                        {
                            state.manager.release(&lease, runtime).await?;
                        }
                        return Ok(Json(saved));
                    }
                    let lease = runtime
                        .lease_for(&id)
                        .map_err(internal)?
                        .ok_or_else(|| workspace_conflict("task lease is no longer active"))?;
                    state.manager.finish(&lease, report).await.map(Json)
                },
            ),
        )
        .route(
            "/local/batches:submit",
            post(
                |State(state): State<LocalAppState>,
                 Json(request): Json<BatchSubmitRequest>| async move {
                    let runtime = state.manager.runtime()?.clone();
                    let root = state.manager.current_tools().root().to_path_buf();
                    let prepared = tokio::task::spawn_blocking(move || {
                        prepare_batch_submission(
                            request.manifest,
                            request.max_parallel,
                            request.base_ref.as_deref(),
                            request.stop_on_error.unwrap_or(false),
                            &root,
                        )
                    })
                    .await
                    .map_err(internal)?
                    .map_err(|message| {
                        error(
                            StatusCode::BAD_REQUEST,
                            "invalid_batch_manifest",
                            message,
                        )
                    })?;
                    let current_tools = state.manager.current_tools();
                    for task in &prepared.manifest.tasks {
                        for command in &task.acceptance {
                            current_tools
                                .validate_batch_acceptance_command(command)
                                .map_err(|message| {
                                    error(
                                        StatusCode::BAD_REQUEST,
                                        "invalid_batch_acceptance",
                                        format!("task '{}': {message}", task.id.as_deref().unwrap_or("<unnamed>")),
                                    )
                                })?;
                        }
                    }
                    let update = runtime.batch_update.lock().await;
                    if runtime
                        .batch_progress(&prepared.batch_id)
                        .map_err(internal)?
                        .is_some()
                    {
                        return Err(workspace_conflict(format!(
                            "batch '{}' already exists",
                            prepared.batch_id
                        )));
                    }
                    let mut checkpoint = prepared.checkpoint;
                    if let Some(manifest) = checkpoint.manifest_json.as_mut() {
                        state.manager.current_tools().redactor().redact_value(manifest);
                    }
                    runtime
                        .prepare_batch_manifest(&mut checkpoint)
                        .map_err(internal)?;
                    checkpoint.revision = 1;
                    let checkpoint_path = runtime
                        .set_batch_checkpoint(&checkpoint)
                        .map_err(internal)?;
                    drop(update);

                    let batch_id = checkpoint.batch_id.clone();
                    let cdp_port = request.cdp_port.unwrap_or(9222);
                    let log_path = runtime
                        .batch_scheduler_log_path(&batch_id)
                        .map_err(internal)?;
                    let child = match spawn_batch_scheduler(
                        &batch_id,
                        state.port,
                        cdp_port,
                        &log_path,
                    ) {
                        Ok(child) => child,
                        Err(spawn_error) => {
                            let mut failed = checkpoint.clone();
                            failed.status = "failed".into();
                            failed.paused_reason = Some("scheduler_spawn_failed".into());
                            failed.updated_at = gemlatch::clock::Utc::now().to_rfc3339();
                            failed.revision = failed.revision.saturating_add(1);
                            let _ = runtime.set_batch_checkpoint(&failed);
                            return Err(error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "batch_scheduler_spawn_failed",
                                spawn_error,
                            ));
                        }
                    };
                    let monitor_runtime = runtime.clone();
                    let monitor_batch_id = batch_id.clone();
                    tokio::spawn(async move {
                        monitor_batch_scheduler(
                            child,
                            monitor_runtime,
                            monitor_batch_id,
                            log_path,
                        )
                        .await;
                    });
                    let token = RuntimeState::batch_state_token(&checkpoint);
                    Ok::<_, HttpError>(Json(json!({
                        "batch_id": batch_id,
                        "status": "queued",
                        "max_parallel": checkpoint.max_parallel,
                        "revision": checkpoint.revision,
                        "checkpoint_path": strip_verbatim_prefix(checkpoint_path),
                        "token": token.clone(),
                        "next_token": token,
                    })))
                },
            )
            .layer(DefaultBodyLimit::max(gemlatch::budgets::HTTP_BODY_BYTES)),
        )
        .route(
            "/local/batches/{batch_id}/wait",
            get(
                |State(state): State<LocalAppState>,
                 AxumPath(batch_id): AxumPath<String>,
                 Query(query): Query<BatchWaitQuery>| async move {
                    validate_batch_id(&batch_id)
                        .map_err(|e| error(StatusCode::BAD_REQUEST, "invalid_batch_id", e))?;
                    let after_token = query.after_token.filter(|token| !token.is_empty());
                    if after_token
                        .as_deref()
                        .is_some_and(|token| !valid_batch_token(token))
                    {
                        return Err(error(
                            StatusCode::BAD_REQUEST,
                            "invalid_wait_token",
                            "after_token must be a 64-digit state token returned by batch_status or batch_wait",
                        ));
                    }
                    let runtime = state.manager.runtime()?.clone();
                    let checkpoint_path = runtime.batch_checkpoint_path(&batch_id).map_err(internal)?;
                    let timeout =
                        Duration::from_millis(query.timeout_ms.unwrap_or(10_000).min(15_000));
                    let deadline = tokio::time::Instant::now() + timeout;
                    let mut changes = runtime.subscribe_batch_changes();
                    let mut baseline = after_token;
                    loop {
                        let Some(checkpoint) =
                            runtime.batch_progress(&batch_id).map_err(internal)?
                        else {
                            return Err(error(
                                StatusCode::NOT_FOUND,
                                "batch_not_found",
                                format!("batch checkpoint '{batch_id}' not found"),
                            ));
                        };
                        let token = RuntimeState::batch_state_token(&checkpoint);
                        let changed = baseline
                            .as_deref()
                            .is_some_and(|previous| previous != token);
                        let attention = matches!(
                            checkpoint.status.as_str(),
                            "paused"
                                | "completed"
                                | "partial"
                                | "failed"
                                | "aborted"
                                | "cancelled"
                        );
                        let terminal = matches!(
                            checkpoint.status.as_str(),
                            "completed" | "partial" | "failed" | "aborted" | "cancelled"
                        );
                        if changed || terminal || (baseline.is_none() && attention) {
                            return Ok::<_, HttpError>(Json(json!({
                                "checkpoint": checkpoint,
                                "token": token,
                                "timed_out": false,
                                "checkpoint_path": strip_verbatim_prefix(&checkpoint_path),
                            })));
                        }
                        if baseline.is_none() {
                            baseline = Some(token.clone());
                        }
                        let remaining =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() {
                            return Ok(Json(json!({
                                "checkpoint": checkpoint,
                                "token": token,
                                "timed_out": true,
                                "checkpoint_path": strip_verbatim_prefix(&checkpoint_path),
                            })));
                        }
                        match tokio::time::timeout(remaining, changes.changed()).await {
                            Ok(Ok(())) => continue,
                            Ok(Err(_)) | Err(_) => {
                                return Ok(Json(json!({
                                    "checkpoint": checkpoint,
                                    "token": token,
                                    "timed_out": true,
                                    "checkpoint_path": strip_verbatim_prefix(&checkpoint_path),
                                })));
                            }
                        }
                    }
                },
            ),
        )
        .route(
            "/local/batches",
            get(|State(state): State<LocalAppState>, Query(query): Query<BatchQuery>| async move {
                let runtime = state.manager.runtime()?.clone();
                tokio::task::spawn_blocking(move || {
                    if query.summary {
                        Ok::<_, HttpError>(Json(runtime.list_batch_summaries().map_err(internal)?).into_response())
                    } else {
                        let bytes = runtime.batch_history_json().map_err(|err| {
                            if err.kind() == std::io::ErrorKind::InvalidData {
                                error(StatusCode::PAYLOAD_TOO_LARGE, "resource_limit", err)
                            } else {
                                internal(err)
                            }
                        })?;
                        Ok(([(axum::http::header::CONTENT_TYPE, "application/json")], bytes).into_response())
                    }
                }).await.map_err(internal)?
            }),
        )
        .route(
            "/local/batches/{batch_id}",
            get(
                |State(state): State<LocalAppState>, AxumPath(batch_id): AxumPath<String>, Query(query): Query<BatchQuery>| async move {
                    validate_batch_id(&batch_id)
                        .map_err(|e| error(StatusCode::BAD_REQUEST, "invalid_batch_id", e))?;
                    let runtime = state.manager.runtime()?.clone();
                    let batch_id_for_read = batch_id.clone();
                    let record = tokio::task::spawn_blocking(move || {
                        if query.summary || query.progress {
                            runtime.batch_progress(&batch_id_for_read)
                        } else {
                            runtime.batch_checkpoint(&batch_id_for_read)
                        }.map_err(internal)
                    }).await.map_err(internal)??;
                    match record {
                        Some(cp) if query.summary => Ok(Json(BatchSummary::from(cp)).into_response()),
                        Some(cp) => {
                            let body = gemlatch::budgets::encode_json(&cp, gemlatch::budgets::HTTP_BODY_BYTES)
                                .map_err(|_| error(StatusCode::PAYLOAD_TOO_LARGE, "resource_limit",
                                    "batch detail exceeds the response budget. Use task batch-status --summary"))?;
                            Ok(([(axum::http::header::CONTENT_TYPE, "application/json")], body).into_response())
                        }
                        None => Err(error(
                            StatusCode::NOT_FOUND,
                            "batch_not_found",
                            format!("batch checkpoint '{batch_id}' not found"),
                        )),
                    }
                },
            )
            .post(
                |State(state): State<LocalAppState>,
                 AxumPath(batch_id): AxumPath<String>,
                 Json(mut checkpoint): Json<BatchCheckpoint>| async move {
                    validate_batch_id(&batch_id)
                        .map_err(|e| error(StatusCode::BAD_REQUEST, "invalid_batch_id", e))?;
                    if checkpoint.manifest_external {
                        return Err(workspace_conflict("external manifest references are managed by the gateway"));
                    }
                    if checkpoint.batch_id != batch_id {
                        return Err(error(
                            StatusCode::BAD_REQUEST,
                            "invalid_batch_id",
                            "checkpoint batch_id does not match the URL",
                        ));
                    }
                    let runtime = state.manager.runtime()?;
                    let _update = runtime.batch_update.lock().await;
                    let current = state.manager.current_tools();
                    let redactor = current.redactor();
                    if let Some(manifest) = checkpoint.manifest_json.as_mut() {
                        redactor.redact_value(manifest);
                    }
                    if let Some(reason) = &mut checkpoint.paused_reason {
                        *reason = redactor.redact(TextKind::Source, reason);
                    }
                    for item in &mut checkpoint.items {
                        if let Some(summary) = &mut item.summary {
                            *summary = redactor.redact(TextKind::Source, summary);
                        }
                        if let Some(err) = &mut item.error {
                            *err = redactor.redact(TextKind::Source, err);
                        }
                    }
                    let supplied_manifest = checkpoint.manifest_json.is_some();
                    if let Some(existing) = runtime.batch_progress(&batch_id).map_err(internal)? {
                        let resuming = checkpoint.scheduler_id != existing.scheduler_id;
                        if checkpoint.items.len() != existing.items.len() || checkpoint.revision != existing.revision || (resuming && (
                            checkpoint.resume_history.len() != existing.resume_history.len() + 1
                            || existing.status == "cancelled"
                            || existing.scheduler_pid.is_some_and(|pid| worker_may_be_alive(pid, existing.scheduler_identity.as_deref()))
                        )) {
                            return Err(workspace_conflict("batch already exists, is active or changed. Use --resume with the latest checkpoint"));
                        }
                        if checkpoint.manifest_json.is_none() {
                            if checkpoint.manifest_hash != existing.manifest_hash {
                                return Err(workspace_conflict("batch manifest changed"));
                            }
                            checkpoint.manifest_external = existing.manifest_external;
                            checkpoint.manifest_json = existing.manifest_json;
                        }
                        if existing.status == "cancelled" {
                            checkpoint.status = "cancelled".into();
                            checkpoint.paused_reason = None;
                        }
                        for (incoming, prev) in
                            checkpoint.items.iter_mut().zip(existing.items.iter())
                        {
                            if incoming.id != prev.id {
                                return Err(workspace_conflict("batch task identity changed"));
                            }
                            if resuming {
                                continue;
                            }
                            if incoming.task_id.is_none() && send_phase_rank(&prev.send_phase) > 0 {
                                incoming.task_id = prev.task_id.clone();
                                incoming.target_id = prev.target_id.clone();
                            }
                            if send_phase_rank(&prev.send_phase) > send_phase_rank(&incoming.send_phase) {
                                incoming.send_phase = prev.send_phase.clone();
                            }
                            if incoming.worker_pid.is_none() {
                                incoming.worker_pid = prev.worker_pid;
                            }
                            if incoming.process_identity.is_none() {
                                incoming.process_identity = prev.process_identity.clone();
                            }
                            if incoming.exit_code.is_none()
                                && matches!(incoming.status.as_str(), "preparing" | "running")
                            {
                                if incoming.task_id.is_none() {
                                    incoming.task_id = prev.task_id.clone();
                                }
                                if incoming.target_id.is_none() {
                                    incoming.target_id = prev.target_id.clone();
                                }
                                if incoming.status == "preparing" && prev.status == "running" {
                                    incoming.status = prev.status.clone();
                                }
                            }
                        }
                    } else if checkpoint.revision != 0 {
                        return Err(workspace_conflict("batch checkpoint disappeared during dispatch"));
                    }
                    if supplied_manifest {
                        runtime.prepare_batch_manifest(&mut checkpoint).map_err(internal)?;
                    }
                    checkpoint.revision = checkpoint.revision.saturating_add(1);
                    let path = runtime
                        .set_batch_checkpoint(&checkpoint)
                        .map_err(internal)?;
                    Ok::<_, HttpError>(Json(json!({
                        "batch_id": batch_id,
                        "status": checkpoint.status,
                        "revision": checkpoint.revision,
                        "manifest_hash": checkpoint.manifest_hash,
                        "checkpoint_path": strip_verbatim_prefix(path),
                    })))
                },
            ).layer(DefaultBodyLimit::max(gemlatch::budgets::HTTP_BODY_BYTES)),
        )
        .route(
            "/local/batches/{batch_id}/manifest",
            get(|State(state): State<LocalAppState>, AxumPath(batch_id): AxumPath<String>| async move {
                validate_batch_id(&batch_id)
                    .map_err(|e| error(StatusCode::BAD_REQUEST, "invalid_batch_id", e))?;
                let runtime = state.manager.runtime()?.clone();
                tokio::task::spawn_blocking(move || {
                    let manifest = runtime.batch_checkpoint(&batch_id).map_err(internal)?
                        .and_then(|cp| cp.manifest_json)
                        .ok_or_else(|| error(StatusCode::NOT_FOUND, "batch_manifest_not_found", batch_id))?;
                    Ok::<_, HttpError>(Json(manifest).into_response())
                }).await.map_err(internal)?
            }),
        )
        .route(
            "/local/batches/{batch_id}/item",
            post(
                |State(state): State<LocalAppState>,
                 AxumPath(batch_id): AxumPath<String>,
                 Json(patch): Json<BatchItemPatchRequest>| async move {
                    validate_batch_id(&batch_id)
                        .map_err(|e| error(StatusCode::BAD_REQUEST, "invalid_batch_id", e))?;
                    let runtime = state.manager.runtime()?;
                    let _update = runtime.batch_update.lock().await;
                    let Some(mut checkpoint) =
                        runtime.batch_progress(&batch_id).map_err(internal)?
                    else {
                        return Err(error(
                            StatusCode::NOT_FOUND,
                            "batch_not_found",
                            format!("batch checkpoint '{batch_id}' not found"),
                        ));
                    };
                    let sending = patch.send_phase.as_deref() == Some("sending");
                    if (sending || patch.check_review_dispatch || patch.status.as_deref() == Some("preparing"))
                        && (checkpoint.status != "running" || checkpoint.paused_reason.is_some()) {
                        return Err(workspace_conflict(format!("batch is {}", checkpoint.status)));
                    }
                    let Some(item) = checkpoint.items.get_mut(patch.index) else {
                        return Err(error(
                            StatusCode::NOT_FOUND,
                            "batch_item_not_found",
                            format!(
                                "batch checkpoint '{batch_id}' has no item at index {}",
                                patch.index
                            ),
                        ));
                    };
                    if item.exit_code.is_some() || (sending && send_phase_rank(&item.send_phase) > 0) {
                        return Err(workspace_conflict("batch item already sent or finished"));
                    }
                    if patch.check_review_dispatch {
                        if item.send_phase != "sent" {
                            return Err(workspace_conflict("review requires a dispatched primary task"));
                        }
                        return Ok(Json(json!({"updated": true})));
                    }
                    if let Some(task_id) = patch.task_id {
                        if item.task_id.as_ref().is_some_and(|bound| bound != &task_id) {
                            return Err(workspace_conflict("batch item already belongs to another worker"));
                        }
                        item.task_id = Some(task_id);
                    }
                    if let Some(target_id) = patch.target_id {
                        item.target_id = Some(target_id);
                    }
                    if let Some(status) = patch.status {
                        item.status = status;
                    }
                    if let Some(send_phase) = patch.send_phase
                        && send_phase_rank(&send_phase) >= send_phase_rank(&item.send_phase) {
                        item.send_phase = send_phase;
                    }
                    if let Some(worker_pid) = patch.worker_pid {
                        item.worker_pid = Some(worker_pid);
                    }
                    if let Some(identity) = patch.process_identity {
                        item.process_identity = Some(identity);
                    }
                    let now = gemlatch::clock::Utc::now().to_rfc3339();
                    item.updated_at = now.clone();
                    checkpoint.updated_at = now;
                    let path = runtime
                        .set_batch_checkpoint(&checkpoint)
                        .map_err(internal)?;
                    Ok::<_, HttpError>(Json(json!({
                        "batch_id": batch_id,
                        "index": patch.index,
                        "updated": true,
                        "checkpoint_path": strip_verbatim_prefix(path),
                    })))
                },
            ),
        )
        .route(
            "/local/batches/{batch_id}/cancel",
            post(
                |State(state): State<LocalAppState>,
                 AxumPath(batch_id): AxumPath<String>,
                 body: Option<Json<CancelTaskRequest>>| async move {
                    validate_batch_id(&batch_id)
                        .map_err(|e| error(StatusCode::BAD_REQUEST, "invalid_batch_id", e))?;
                    let runtime = state.manager.runtime()?;
                    let bus = state.server.task_bus().ok_or_else(|| {
                        error(
                            StatusCode::FORBIDDEN,
                            "delegate_disabled",
                            "delegate mode is disabled; restart with --enable-delegate",
                        )
                    })?;
                    let req = body.map(|Json(v)| v).unwrap_or_default();
                    // Serialize the durable stop with submission and send authorization.
                    let _switch = state.manager.switch_lock.lock().await;
                    let _update = runtime.batch_update.lock().await;
                    let mut checkpoint = runtime.batch_progress(&batch_id).map_err(internal)?
                        .ok_or_else(|| error(StatusCode::NOT_FOUND, "batch_not_found", &batch_id))?;
                    if matches!(checkpoint.status.as_str(), "queued" | "running" | "paused") {
                        checkpoint.status = "cancelled".into();
                        checkpoint.paused_reason = None;
                        checkpoint.updated_at = gemlatch::clock::Utc::now().to_rfc3339();
                        checkpoint.revision = checkpoint.revision.saturating_add(1);
                        runtime.set_batch_checkpoint(&checkpoint).map_err(internal)?;
                    }
                    let mut cancelled_task_ids = Vec::new();
                    let mut aborted_inflight = 0usize;
                    for tid in bus.active_task_ids() {
                        let matches_batch = bus
                            .get_task(&tid)
                            .ok()
                            .is_some_and(|snap| snap.task.batch_id.as_deref() == Some(batch_id.as_str()));
                        if !matches_batch {
                            continue;
                        }
                        if let Ok((record, changed)) = bus.cancel_with_transition(&tid) {
                            if changed {
                                cancelled_task_ids.push(tid.clone());
                                if req.abort_inflight {
                                    aborted_inflight += state.server.execution_guard().cancel_task(&tid);
                                }
                            }
                            if record.status.is_terminal() && !record.managed {
                                state
                                    .manager
                                    .task_tools
                                    .write()
                                    .expect("task_tools lock")
                                    .remove(&tid);
                            }
                        }
                    }
                    Ok::<_, HttpError>(Json(json!({
                        "batch_id": batch_id,
                        "cancelled_task_ids": cancelled_task_ids,
                        "aborted_inflight": aborted_inflight,
                    })))
                },
            ),
        )
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use gemlatch::clock::{TimeDelta, Utc};
    use gemlatch::tools::AgentTools;
    fn fixture() -> (tempfile::TempDir, WorkspaceManager, Lease) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let allowlist = temp.path().join("allowlist.toml");
        std::fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let tools = AgentTools::new_with_options(&root, &allowlist, false, vec![allowlist.clone()])
            .unwrap()
            .with_delegate(true)
            .unwrap();
        let runtime = Arc::new(RuntimeState::open(temp.path(), 3011).unwrap());
        let manager = WorkspaceManager {
            workspace_lock: std::sync::Mutex::new(std::collections::HashMap::new()),
            current: Arc::new(std::sync::RwLock::new(Arc::new(tools))),
            task_tools: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            switch_lock: tokio::sync::Mutex::new(()),
            allowlist_path: allowlist,
            key_file_path: temp.path().join("key"),
            allow_shell_exec: false,
            enable_delegate: true,
            allow_read_image: false,
            readonly_hints_all: false,
            writes_paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            unrestricted_fs: false,
            protected_paths: vec![],
            cli_read_roots: vec![],
            allow_broad_read_root: false,
            no_redact: false,
            redaction_key: None,
            runtime: Some(runtime),
        };
        let lease = Lease {
            task_id: "t_abc".into(),
            original_root: root.clone(),
            active_root: root,
            worker_pid: Some(std::process::id()),
            expires_at: Utc::now() + TimeDelta::seconds(600),
            isolation: None,
        };
        (temp, manager, lease)
    }

    #[tokio::test]
    async fn oversized_worker_report_is_readable_and_preserves_the_saved_terminal_state() {
        let (_temp, manager, _) = fixture();
        let req = serde_json::from_value(json!({"prompt":"start", "managed":{}})).unwrap();
        manager.submit_task(req).await.unwrap();
        let lease = manager.managed_lease().unwrap().unwrap();
        let id = &lease.task_id;
        manager
            .current_tools()
            .task_bus()
            .unwrap()
            .cancel_task(id)
            .unwrap();
        let stat = "文\n\"\\".repeat(200_000);
        let report = DelegateReport {
            task_id: id.clone(),
            status: TaskStatus::Failed,
            summary: "late worker failure".into(),
            git_diff_stat: stat.clone(),
            ..Default::default()
        };
        let finished = manager.finish(&lease, report).await.unwrap();
        assert!(finished.partial_output);
        assert_eq!(finished.status, TaskStatus::Cancelled);
        assert!(
            finished
                .worker_error
                .as_deref()
                .unwrap()
                .contains("late worker failure")
        );
        let runtime = manager.runtime().unwrap();
        let saved = runtime.completed_report(id).unwrap().unwrap();
        assert_eq!(saved.status, finished.status);
        assert!(serde_json::to_vec(&saved).unwrap().len() <= 1024 * 1024);
        let full: Value =
            serde_json::from_slice(&std::fs::read(runtime.full_report_path(id).unwrap()).unwrap())
                .unwrap();
        assert_eq!(full["status"], "cancelled");
        assert_eq!(full["git_diff_stat"], stat);
        assert!(manager.managed_lease().unwrap().is_none());
    }

    #[tokio::test]
    async fn recovery_without_worker_report_preserves_completion_and_risks() {
        let (_temp, manager, _) = fixture();
        let req = serde_json::from_value(json!({"prompt":"start", "managed":{}})).unwrap();
        manager.submit_task(req).await.unwrap();
        let lease = manager.managed_lease().unwrap().unwrap();
        let req =
            serde_json::from_value(json!({"status":"completed", "risk_points":["follow up"]}))
                .unwrap();
        manager
            .current_tools()
            .task_bus()
            .unwrap()
            .finalize_task(&lease.task_id, req)
            .unwrap();
        manager.recover(&lease).await.unwrap();
        let saved = manager
            .runtime()
            .unwrap()
            .completed_report(&lease.task_id)
            .unwrap()
            .unwrap();
        assert_eq!(saved.status, TaskStatus::Completed);
        assert_eq!(saved.exit_code, EXIT_COMPLETED);
        assert_eq!(saved.risk_points, ["follow up"]);
        assert!(saved.worker_error.is_some());
    }

    #[tokio::test]
    async fn workspace_switch_claim_is_transactional_across_instances() {
        use gemlatch::runtime_state::WorkspaceLock;
        let (temp, manager, lease) = fixture();
        let target = temp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        manager.claim_workspace(&lease.original_root).unwrap();
        let current = manager.current_tools();

        let competing_owner = WorkspaceLock::acquire(&target).unwrap();
        assert_eq!(
            manager.switch_root(&target).await.unwrap_err().0,
            StatusCode::CONFLICT
        );
        assert!(Arc::ptr_eq(&current, &manager.current_tools()));
        drop(competing_owner);

        // Loading the candidate can fail after its lock has been acquired.
        let config = std::fs::read(&manager.allowlist_path).unwrap();
        std::fs::write(&manager.allowlist_path, "invalid = [").unwrap();
        assert_eq!(
            manager.switch_root(&target).await.unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        assert!(Arc::ptr_eq(&current, &manager.current_tools()));
        assert!(WorkspaceLock::acquire(&lease.original_root).is_err());
        drop(WorkspaceLock::acquire(&target).expect("failed switch leaked target lock"));

        std::fs::write(&manager.allowlist_path, config).unwrap();
        manager.switch_root(&target).await.unwrap();
        assert_eq!(
            manager.current_tools().root(),
            std::fs::canonicalize(&target).unwrap()
        );
        assert!(WorkspaceLock::acquire(&target).is_err());
        drop(WorkspaceLock::acquire(&lease.original_root).expect("old workspace remained locked"));
        drop(manager);
        drop(WorkspaceLock::acquire(&target).expect("shutdown did not release workspace"));
    }

    #[tokio::test]
    async fn restart_reclaims_both_managed_roots_only_after_previous_owner_exits() {
        use gemlatch::runtime_state::WorkspaceLock;
        let (temp, manager, mut lease) = fixture();
        lease.active_root = temp.path().join("active");
        std::fs::create_dir(&lease.active_root).unwrap();
        manager.runtime.as_ref().unwrap().set_lease(&lease).unwrap();
        manager.resume_managed_workspace().await.unwrap();
        assert_eq!(
            manager.current_tools().root(),
            std::fs::canonicalize(&lease.active_root).unwrap()
        );
        assert!(WorkspaceLock::acquire(&lease.original_root).is_err());
        assert!(WorkspaceLock::acquire(&lease.active_root).is_err());

        let (_other_temp, mut restarted, _) = fixture();
        restarted.runtime = Some(Arc::new(RuntimeState::open(temp.path(), 3011).unwrap()));
        assert!(restarted.resume_managed_workspace().await.is_err());
        drop(manager);
        restarted.resume_managed_workspace().await.unwrap();
        assert!(WorkspaceLock::acquire(&lease.original_root).is_err());
        assert!(WorkspaceLock::acquire(&lease.active_root).is_err());
        assert!(restarted.switch_root(&lease.original_root).await.is_err());
        drop(restarted);
        drop(WorkspaceLock::acquire(&lease.original_root).unwrap());
        drop(WorkspaceLock::acquire(&lease.active_root).unwrap());
    }

    #[test]
    fn task_report_waits_for_cleanup_but_exposes_retained_worktree() {
        use gemlatch::runtime_state::IsolationResult;
        let (_temp, manager, mut lease) = fixture();
        let bus = manager.current_tools().task_bus().unwrap();
        let task = bus
            .submit_task(serde_json::from_value(json!({"prompt":"build"})).unwrap())
            .unwrap();
        bus.cancel_task(&task.task_id).unwrap();
        let mut snapshot = bus.get_task(&task.task_id).unwrap();
        snapshot.task.managed = true;
        lease.task_id = task.task_id.clone();
        let runtime = manager.runtime.as_ref().unwrap();
        runtime.set_lease(&lease).unwrap();
        let mut report = DelegateReport {
            task_id: task.task_id,
            status: TaskStatus::Cancelled,
            isolation: Some(IsolationResult {
                artifact_status: Some("verified".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        runtime.set_completed_report(&report).unwrap();
        assert!(
            manager
                .task_response(snapshot.clone(), String::new())
                .unwrap()["delegate_report"]
                .is_null()
        );

        report.isolation.as_mut().unwrap().artifact_status = Some("worktree_retained".into());
        report.isolation.as_mut().unwrap().retained_worktree = Some(lease.active_root.clone());
        runtime.set_completed_report(&report).unwrap();
        let visible = manager
            .task_response(snapshot.clone(), String::new())
            .unwrap();
        assert_eq!(
            visible["delegate_report"]["artifact_status"],
            "worktree_retained"
        );
        assert_eq!(
            visible["delegate_report"]["retained_worktree"],
            json!(lease.active_root)
        );

        report.isolation.as_mut().unwrap().retained_worktree = None;
        runtime.set_completed_report(&report).unwrap();
        runtime.clear_lease().unwrap();
        assert!(
            manager
                .task_response(snapshot.clone(), String::new())
                .unwrap()["delegate_report"]
                .is_object()
        );
        lease.task_id = "t_def".into();
        runtime.set_lease(&lease).unwrap();
        assert!(
            manager.task_response(snapshot, String::new()).unwrap()["delegate_report"].is_object()
        );
    }

    #[test]
    fn acceptance_is_independent_of_other_tools_and_has_own_deadline() {
        let (_temp, manager, mut lease) = fixture();
        let bus = manager.current_tools().task_bus().unwrap();
        let request: SubmitTaskRequest = serde_json::from_value(json!({"prompt":"build", "acceptance_commands":["check"], "acceptance_timeout_sec":600})).unwrap();
        let task = bus.submit_task(request).unwrap();
        lease.task_id = task.task_id.clone();
        bus.claim_pending_task(Some(&task.task_id)).unwrap();
        bus.on_tool_start("report_task_done");
        let acceptance = bus.begin_acceptance(&task.task_id, 1).unwrap();
        bus.on_tool_start("batch_read");
        bus.on_tool_finish("batch_read", true, 1);
        lease.expires_at = Utc::now();
        let now = unix_now();
        manager
            .runtime
            .as_ref()
            .unwrap()
            .set_worker_health(&WorkerHealth {
                task_id: lease.task_id.clone(),
                process_identity: process_identity(std::process::id()),
                heartbeat_unix: now,
                progress_unix: now,
                ..Default::default()
            })
            .unwrap();
        assert!(!manager.recovery_needed(&lease).unwrap());
        drop(acceptance);
        bus.on_tool_finish("report_task_done", true, 1);
        assert!(manager.recovery_needed(&lease).unwrap());
    }
    #[tokio::test]
    async fn monitor_keeps_lease_when_cancellation_record_is_unreadable() {
        let (temp, manager, mut lease) = fixture();
        lease.worker_pid = None;
        lease.expires_at = Utc::now() - TimeDelta::seconds(1);
        let runtime = manager.runtime.as_ref().unwrap().clone();
        runtime.set_lease(&lease).unwrap();
        std::fs::write(
            temp.path().join(".runtime/3011/worker_health.json"),
            "broken health record",
        )
        .unwrap();
        let manager = Arc::new(manager);
        let guard = ExecutionGuard::new();
        let active_call = guard.register("in-flight").unwrap();
        let shutdown = CancellationToken::new();
        manager.monitor_managed_tasks(guard, shutdown.clone());
        let diagnostic = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(record) = runtime.recovery_diagnostic().unwrap() {
                    break record;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        shutdown.cancel();
        assert_eq!(diagnostic.status, "blocked");
        assert!(
            diagnostic
                .reason
                .contains("cannot persist worker cancellation")
        );
        assert!(!active_call.is_cancelled());
        assert!(runtime.lease().unwrap().is_some());
        assert!(lease.active_root.is_dir());
    }
    #[test]
    fn completed_tools_refresh_progress_without_task_sequence_changes() {
        let (_temp, manager, mut lease) = fixture();
        let bus = manager.current_tools().task_bus().unwrap();
        let task = bus
            .submit_task(serde_json::from_value(json!({"prompt":"build"})).unwrap())
            .unwrap();
        lease.task_id = task.task_id.clone();
        let now = unix_now();
        manager
            .runtime
            .as_ref()
            .unwrap()
            .set_worker_health(&WorkerHealth {
                task_id: task.task_id.clone(),
                process_identity: process_identity(std::process::id()),
                heartbeat_unix: now,
                progress_unix: now - 901,
                progress_seq: bus.get_task(&task.task_id).unwrap().seq,
                ..Default::default()
            })
            .unwrap();
        bus.on_tool_start("safe_patch");
        bus.on_tool_finish("safe_patch", true, 1);
        assert!(!manager.recovery_needed(&lease).unwrap());
    }
    #[test]
    fn live_pid_does_not_keep_expired_legacy_lease_forever() {
        let (_temp, manager, mut lease) = fixture();
        lease.expires_at = Utc::now() - TimeDelta::seconds(1);
        assert!(manager.recovery_needed(&lease).unwrap());
    }
    #[test]
    fn stale_heartbeat_pid_reuse_and_restart_are_detected() {
        let (_temp, manager, lease) = fixture();
        let runtime = manager.runtime.as_ref().unwrap();
        let now = unix_now();
        let mut health = WorkerHealth {
            task_id: lease.task_id.clone(),
            process_identity: process_identity(std::process::id()),
            heartbeat_unix: now,
            progress_unix: now,
            phase: "executing".into(),
            ..Default::default()
        };
        runtime.set_worker_health(&health).unwrap();
        assert!(!manager.recovery_needed(&lease).unwrap());
        health.heartbeat_unix = now - 31;
        runtime.set_worker_health(&health).unwrap();
        assert!(manager.recovery_needed(&lease).unwrap());
        health.heartbeat_unix = now;
        health.process_identity = Some("previous-process-start".into());
        runtime.set_worker_health(&health).unwrap();
        assert!(manager.recovery_needed(&lease).unwrap());
        let reopened = RuntimeState::open(_temp.path(), 3011).unwrap();
        assert_eq!(
            reopened.worker_health().unwrap().unwrap().process_identity,
            health.process_identity
        );
    }

    fn git_fixture() -> (tempfile::TempDir, WorkspaceManager, std::path::PathBuf) {
        let (temp, manager, lease) = fixture();
        let root = lease.original_root;
        std::fs::write(root.join("README.md"), "hello\n").unwrap();
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["add", "README.md"]);
        run_git(&["commit", "-q", "-m", "init"]);
        manager.claim_workspace(&root).unwrap();
        (temp, manager, root)
    }

    #[tokio::test]
    async fn concurrent_review_uses_completed_writer_worktree() {
        let (_temp, manager, _) = git_fixture();
        let writer = manager
            .submit_task(
                serde_json::from_value(json!({
                    "prompt":"write", "allow_concurrent":true, "managed":{"isolate":true}
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let owner = writer["task_id"].as_str().unwrap();
        let second = manager
            .submit_task(
                serde_json::from_value(json!({
                    "prompt":"other write", "allow_concurrent":true, "managed":{"isolate":true}
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let other_owner = second["task_id"].as_str().unwrap();
        let review = json!({"prompt":"review", "template":"review", "allow_concurrent":true, "lease_owner":owner});
        assert!(
            manager
                .submit_task(serde_json::from_value(review.clone()).unwrap())
                .await
                .is_err()
        );
        let bus = manager.current_tools().task_bus().unwrap();
        bus.finalize_task(
            owner,
            serde_json::from_value(json!({"status":"completed"})).unwrap(),
        )
        .unwrap();
        let result = manager
            .submit_task(serde_json::from_value(review).unwrap())
            .await
            .unwrap();
        let reviewer = result["task_id"].as_str().unwrap();
        assert_ne!(reviewer, owner);
        {
            let registry = manager.task_tools.read().unwrap();
            assert_eq!(registry[reviewer].root(), registry[owner].root());
            assert_ne!(registry[reviewer].root(), registry[other_owner].root());
            assert_ne!(registry[reviewer].root(), manager.current_tools().root());
        }
        assert!(result["report_path"].is_string());
        bus.cancel_with_transition(reviewer).unwrap();
        let lease = manager
            .runtime()
            .unwrap()
            .lease_for(owner)
            .unwrap()
            .unwrap();
        manager.recover(&lease).await.unwrap();
        bus.cancel_with_transition(other_owner).unwrap();
        let other_lease = manager
            .runtime()
            .unwrap()
            .lease_for(other_owner)
            .unwrap()
            .unwrap();
        manager.recover(&other_lease).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_writers_must_request_isolation() {
        let (_temp, manager, _) = git_fixture();
        for managed in [Value::Null, json!({"isolate": false})] {
            let request = serde_json::from_value(
                json!({"prompt":"write", "allow_concurrent":true, "managed":managed}),
            )
            .unwrap();
            let (status, _) = manager.submit_task(request).await.unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        assert!(manager.all_managed_leases().unwrap().is_empty());
    }

    #[tokio::test]
    async fn concurrent_isolated_tasks_keep_independent_leases_locks_and_recovery() {
        use gemlatch::runtime_state::WorkspaceLock;
        let (_temp, manager, root) = git_fixture();
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        let req_a: SubmitTaskRequest = serde_json::from_value(json!({
            "prompt": "concurrent A",
            "allow_concurrent": true,
            "managed": { "isolate": true }
        }))
        .unwrap();
        let req_b: SubmitTaskRequest = serde_json::from_value(json!({
            "prompt": "concurrent B",
            "allow_concurrent": true,
            "managed": { "isolate": true }
        }))
        .unwrap();

        let resp_a = manager.submit_task(req_a).await.unwrap();
        let resp_b = manager.submit_task(req_b).await.unwrap();
        let id_a = resp_a["task_id"].as_str().unwrap().to_owned();
        let id_b = resp_b["task_id"].as_str().unwrap().to_owned();
        assert_ne!(id_a, id_b);
        assert_eq!(manager.current_tools().root(), canonical_root);
        assert_eq!(manager.all_managed_leases().unwrap().len(), 2);
        assert_eq!(manager.task_tools.read().unwrap().len(), 2);

        let runtime = manager.runtime().unwrap().clone();
        let mut lease_a = runtime.lease_for(&id_a).unwrap().unwrap();
        let mut lease_b = runtime.lease_for(&id_b).unwrap().unwrap();
        assert_ne!(lease_a.active_root, lease_b.active_root);
        assert!(WorkspaceLock::acquire(&lease_a.active_root).is_err());
        assert!(WorkspaceLock::acquire(&lease_b.active_root).is_err());

        // Expire task A (no worker), keep task B healthy and alive.
        lease_a.worker_pid = None;
        lease_a.expires_at = Utc::now() - TimeDelta::seconds(5);
        runtime.set_lease_for(&lease_a).unwrap();

        lease_b.worker_pid = Some(std::process::id());
        lease_b.expires_at = Utc::now() + TimeDelta::seconds(600);
        runtime.set_lease_for(&lease_b).unwrap();
        let now = unix_now();
        runtime
            .set_worker_health_for(&WorkerHealth {
                task_id: id_b.clone(),
                process_identity: process_identity(std::process::id()),
                heartbeat_unix: now,
                progress_unix: now,
                phase: "executing".into(),
                phase_started_unix: now,
                ..Default::default()
            })
            .unwrap();

        let manager = Arc::new(manager);
        let guard = ExecutionGuard::new();
        let shutdown = CancellationToken::new();
        manager.monitor_managed_tasks(guard, shutdown.clone());

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if runtime.lease_for(&id_a).unwrap().is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        shutdown.cancel();

        let bus = manager.current_tools().task_bus().unwrap();
        assert_eq!(
            bus.get_task(&id_a).unwrap().task.status,
            TaskStatus::TimedOut
        );
        assert!(!bus.get_task(&id_b).unwrap().task.status.is_terminal());
        assert!(runtime.lease_for(&id_b).unwrap().is_some());
        assert!(!manager.task_tools.read().unwrap().contains_key(&id_a));
        assert!(manager.task_tools.read().unwrap().contains_key(&id_b));
        assert!(WorkspaceLock::acquire(&root).is_err());
        assert!(WorkspaceLock::acquire(&lease_b.active_root).is_err());

        // Cleanup task B so temp dir deletes cleanly on Windows.
        manager.release(&lease_b, &runtime).await.unwrap();
    }

    #[tokio::test]
    async fn legacy_lease_rejects_concurrent_submission_with_conflict() {
        let (_temp, manager, lease) = fixture();
        manager.runtime.as_ref().unwrap().set_lease(&lease).unwrap();
        let req: SubmitTaskRequest = serde_json::from_value(json!({
            "prompt": "swarm task",
            "allow_concurrent": true
        }))
        .unwrap();
        let err = manager.submit_task(req).await.unwrap_err();
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(
            err.1.0["message"]
                .as_str()
                .unwrap()
                .contains("legacy single-task lease is active")
        );
    }

    #[tokio::test]
    async fn local_batches_checkpoint_and_cancel_roundtrip() {
        use gemlatch::local_http::{get_json, post_json};
        use gemlatch::tools::{McpServer, ToolOptions};

        let (temp, manager, _) = fixture();
        let key_file = temp.path().join("secret.key");
        let key = crate::auth::load_key(&key_file, false).unwrap();
        let server = McpServer::from_shared_with_registry(
            manager.current.clone(),
            manager.task_tools.clone(),
            ExecutionGuard::new(),
            ToolOptions {
                allow_shell_exec: false,
                enable_delegate: true,
                allow_read_image: false,
                readonly_hints_all: false,
            },
        );
        let manager = Arc::new(manager);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let shutdown = CancellationToken::new();
        let router = crate::server::app(server, manager.clone(), key, port, shutdown.clone());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });

        let batch_id = "batch_stage2_01";
        let cp = BatchCheckpoint {
            schema_version: 1,
            batch_id: batch_id.into(),
            status: "running".into(),
            max_parallel: 2,
            ..Default::default()
        };
        let timeout = Duration::from_secs(5);
        let saved: Value = post_json(
            port,
            &format!("/local/batches/{batch_id}"),
            &serde_json::to_value(&cp).unwrap(),
            timeout,
        )
        .await
        .unwrap();
        assert_eq!(saved["batch_id"], batch_id);
        assert!(saved["checkpoint_path"].as_str().is_some());

        for idx in 0..2 {
            let req: SubmitTaskRequest = serde_json::from_value(json!({
                "prompt": format!("batch item {idx}"),
                "template": "recon",
                "allow_concurrent": true,
                "batch_id": batch_id,
                "batch_index": idx
            }))
            .unwrap();
            manager.submit_task(req).await.unwrap();
        }

        let fetched: BatchCheckpoint =
            get_json(port, &format!("/local/batches/{batch_id}"), timeout)
                .await
                .unwrap();
        assert_eq!(fetched.batch_id, batch_id);
        assert_eq!(fetched.status, "running");

        let listed: Vec<BatchCheckpoint> = get_json(port, "/local/batches", timeout).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].batch_id, batch_id);

        let cancelled: Value = post_json(
            port,
            &format!("/local/batches/{batch_id}/cancel"),
            &json!({"abort_inflight": true}),
            timeout,
        )
        .await
        .unwrap();
        assert_eq!(cancelled["batch_id"], batch_id);
        assert_eq!(cancelled["cancelled_task_ids"].as_array().unwrap().len(), 2);

        let after: BatchCheckpoint = get_json(port, &format!("/local/batches/{batch_id}"), timeout)
            .await
            .unwrap();
        assert_eq!(after.status, "cancelled");
        assert!(manager.task_tools.read().unwrap().is_empty());

        shutdown.cancel();
        handle.abort();
    }

    #[tokio::test]
    async fn batch_checkpoint_redacts_manifest_json_and_item_patch_updates_atomically() {
        use gemlatch::local_http::{LocalHttpError, get_json, post_json};
        use gemlatch::runtime_state::BatchCheckpointItem;
        use gemlatch::tools::{McpServer, ToolOptions};

        let (temp, manager, _lease) = fixture();
        let key_file = temp.path().join("secret.key");
        let key = crate::auth::load_key(&key_file, false).unwrap();
        let server = McpServer::from_shared_with_registry(
            manager.current.clone(),
            manager.task_tools.clone(),
            ExecutionGuard::new(),
            ToolOptions {
                allow_shell_exec: false,
                enable_delegate: true,
                allow_read_image: false,
                readonly_hints_all: false,
            },
        );
        let manager = Arc::new(manager);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = CancellationToken::new();
        let router = crate::server::app(server, manager.clone(), key, port, shutdown.clone());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });

        let timeout = Duration::from_secs(5);
        let batch_id = "batch_redact_patch_01";

        // Patching before checkpoint exists returns 404 gracefully.
        let missing = post_json::<Value>(
            port,
            &format!("/local/batches/{batch_id}/item"),
            &json!({"index": 0, "status": "preparing"}),
            timeout,
        )
        .await;
        assert!(matches!(
            missing,
            Err(LocalHttpError::HttpStatus { status: 404, .. })
        ));

        let fake_secret = format!("{}{}", "ghp_", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let cp = BatchCheckpoint {
            schema_version: 1,
            batch_id: batch_id.into(),
            status: "running".into(),
            max_parallel: 2,
            manifest_json: Some(json!({
                "tasks": [
                    { "id": "t0", "prompt": format!("Use token {fake_secret} to test") },
                    { "id": "t1", "prompt": "Untouched sibling" }
                ]
            })),
            items: vec![
                BatchCheckpointItem {
                    id: "t0".into(),
                    index: 0,
                    status: "preparing".into(),
                    send_phase: "not_sent".into(),
                    ..Default::default()
                },
                BatchCheckpointItem {
                    id: "t1".into(),
                    index: 1,
                    status: "queued".into(),
                    send_phase: "not_sent".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let saved: Value = post_json(
            port,
            &format!("/local/batches/{batch_id}"),
            &serde_json::to_value(&cp).unwrap(),
            timeout,
        )
        .await
        .unwrap();
        let cp_path = saved["checkpoint_path"].as_str().unwrap();
        let raw_on_disk = std::fs::read_to_string(cp_path).unwrap();
        assert!(
            !raw_on_disk.contains(&fake_secret),
            "secret in manifest_json must be redacted on disk"
        );
        assert!(
            raw_on_disk.contains("[REDACTED"),
            "expected redaction marker on disk, got: {raw_on_disk}"
        );

        let patched: Value = post_json(
            port,
            &format!("/local/batches/{batch_id}/item"),
            &json!({
                "index": 0,
                "task_id": "task_20261215_000001_abcdef",
                "target_id": "TAB_7",
                "status": "running",
                "send_phase": "sending",
                "worker_pid": 4242,
                "process_identity": "pid-ident-4242"
            }),
            timeout,
        )
        .await
        .unwrap();
        assert_eq!(patched["updated"], true);

        let fetched: BatchCheckpoint =
            get_json(port, &format!("/local/batches/{batch_id}"), timeout)
                .await
                .unwrap();
        assert_eq!(
            fetched.items[0].task_id.as_deref(),
            Some("task_20261215_000001_abcdef")
        );
        assert_eq!(fetched.manifest_hash, fetched.saved_manifest_hash());
        assert_eq!(fetched.items[0].target_id.as_deref(), Some("TAB_7"));
        assert_eq!(fetched.items[0].status, "running");
        assert_eq!(fetched.items[0].send_phase, "sending");
        assert_eq!(fetched.items[0].worker_pid, Some(4242));
        assert_eq!(
            fetched.items[0].process_identity.as_deref(),
            Some("pid-ident-4242")
        );
        assert!(!fetched.items[0].updated_at.is_empty());
        // Sibling item must remain completely untouched.
        assert_eq!(fetched.items[1].status, "queued");
        assert_eq!(fetched.items[1].send_phase, "not_sent");
        assert!(fetched.items[1].task_id.is_none());

        shutdown.cancel();
        handle.abort();
    }
}
