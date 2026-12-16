use serde_json::{Value, json};
use tempfile::tempdir;

use super::session::{
    DelegateSession, is_fresh_gemini_app_url, load_session, maybe_update_session_chat_url,
    save_session,
};
use super::*;
use crate::task_bus::TaskStatus;

#[test]
fn specific_gemini_chat_url_detection() {
    assert!(is_specific_gemini_chat_url(
        "https://gemini.google.com/app/9f3eb000901ad530"
    ));
    assert!(is_specific_gemini_chat_url(
        "https://gemini.google.com/u/1/app/9f3eb000901ad530?hl=en"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/app"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/app/"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/app?hl=en"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/u/1/app"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://example.com/app/9f3eb000901ad530"
    ));
    assert!(!is_specific_gemini_chat_url("about:blank"));

    assert!(is_fresh_gemini_app_url("https://gemini.google.com/app"));
    assert!(is_fresh_gemini_app_url("https://gemini.google.com/app/"));
    assert!(is_fresh_gemini_app_url(
        "https://gemini.google.com/app?hl=en"
    ));
    assert!(is_fresh_gemini_app_url("https://gemini.google.com/u/0/app"));
    assert!(is_fresh_gemini_app_url(
        "https://gemini.google.com/u/2/app/?hl=en"
    ));
    assert!(!is_fresh_gemini_app_url(
        "https://gemini.google.com/app/9f3eb000901ad530"
    ));
    assert!(!is_fresh_gemini_app_url(
        "https://gemini.google.com/u/1/app/9f3eb000901ad530"
    ));
    assert!(!is_fresh_gemini_app_url("https://example.com/app"));
    assert!(!is_fresh_gemini_app_url("about:blank"));
}

#[test]
fn session_chat_url_updates_only_for_specific_urls_without_regression() {
    let dir = tempdir().unwrap();
    let mut session = DelegateSession {
        target_id: "TAB_1".into(),
        chat_url: "https://gemini.google.com/app".into(),
        mentioned_app: Some("gemlatch".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Hydrogen".into()),
        updated_at: "t0".into(),
    };
    save_session(dir.path(), &session).unwrap();
    let mut last_saved = String::new();

    // Bare /app never overwrites.
    maybe_update_session_chat_url(
        true,
        Some(dir.path()),
        &mut session,
        &mut last_saved,
        "https://gemini.google.com/app?hl=en",
    );
    assert_eq!(session.chat_url, "https://gemini.google.com/app");
    assert!(last_saved.is_empty());

    // Redirect to specific /app/<id> updates disk and memory.
    let specific = "https://gemini.google.com/app/9f3eb000901ad530";
    maybe_update_session_chat_url(
        true,
        Some(dir.path()),
        &mut session,
        &mut last_saved,
        specific,
    );
    assert_eq!(session.chat_url, specific);
    assert_eq!(last_saved, specific);
    let reloaded = load_session(dir.path()).unwrap();
    assert_eq!(reloaded.chat_url, specific);

    // Subsequent bare /app never regresses saved specific URL.
    maybe_update_session_chat_url(
        true,
        Some(dir.path()),
        &mut session,
        &mut last_saved,
        "https://gemini.google.com/app",
    );
    assert_eq!(session.chat_url, specific);
    assert_eq!(load_session(dir.path()).unwrap().chat_url, specific);

    // persist_session = false updates in-memory only, never overwrites disk.
    let other = "https://gemini.google.com/app/1111111111111111";
    maybe_update_session_chat_url(
        false,
        Some(dir.path()),
        &mut session,
        &mut last_saved,
        other,
    );
    assert_eq!(load_session(dir.path()).unwrap().chat_url, specific);
}

#[test]
fn refined_exit_codes_and_reasons_cover_all_states() {
    assert_eq!(exit_code_for_status(TaskStatus::Completed), 0);
    assert_eq!(exit_code_for_status(TaskStatus::Failed), 2);
    assert_eq!(exit_code_for_status(TaskStatus::NeedsInput), 3);
    assert_eq!(exit_code_for_status(TaskStatus::NeedsHuman), 4);
    assert_eq!(exit_code_for_status(TaskStatus::TimedOut), 5);
    assert_eq!(exit_code_for_status(TaskStatus::Cancelled), 6);
    assert_eq!(exit_code_for_status(TaskStatus::CompletedUnreported), 7);

    assert_eq!(DelegateErrorKind::LocalError.exit_code(), 1);
    assert_eq!(DelegateErrorKind::GatewayUnreachable.exit_code(), 10);
    assert_eq!(DelegateErrorKind::WorkspaceConflict.exit_code(), 11);
    assert_eq!(DelegateErrorKind::CdpUnavailable.exit_code(), 12);
    assert_eq!(DelegateErrorKind::GateMismatch.exit_code(), 13);
    assert_eq!(exit_reason_for_code(14), "review_rejected");
}

#[test]
fn parses_candidate_models_review_findings_and_batch_priority() {
    let parsed =
        parse_web_model_candidates(&["Hydrogen, Pro".into(), "pro".into(), " , Thinking ".into()]);
    assert_eq!(parsed, vec!["Hydrogen", "Pro", "Thinking"]);

    let (v1, b1, w1) = parse_review_findings(
        "[BLOCKER] Race condition\n[WARNING] Missing doc\nVERDICT: CHANGES_REQUESTED",
    );
    assert_eq!(v1.as_deref(), Some("CHANGES_REQUESTED"));
    assert_eq!(b1, 1);
    assert_eq!(w1, 1);

    let (v2, b2, w2) = parse_review_findings("[NIT] Minor naming\nVERDICT: APPROVE");
    assert_eq!(v2.as_deref(), Some("APPROVE"));
    assert_eq!(b2, 0);
    assert_eq!(w2, 0);

    let (v3, _, _) = parse_review_findings("**VERDICT: APPROVE**");
    assert_eq!(v3.as_deref(), Some("APPROVE"));

    let (v4, _, _) = parse_review_findings("### VERDICT: CHANGES_REQUESTED");
    assert_eq!(v4.as_deref(), Some("CHANGES_REQUESTED"));

    let (v5, _, _) =
        parse_review_findings("There are no CHANGES_REQUESTED and I cannot APPROVE yet.");
    assert_eq!(v5, None);

    let (v6, _, _) = parse_review_findings("Do not APPROVE; please address the nits.");
    assert_eq!(v6, None);

    let (v7, b7, w7) = parse_review_findings(
        "Findings:\n- No [BLOCKER] or [WARNING] issues found.\n- [NIT] Minor wording.\n```\n[BLOCKER] inside code block\n```\nVERDICT: APPROVE",
    );
    assert_eq!(v7.as_deref(), Some("APPROVE"));
    assert_eq!(b7, 0);
    assert_eq!(w7, 0);

    let (v8, b8, w8) = parse_review_findings(
        "1. **[BLOCKER]** Real issue\n- [WARNING] Minor risk\nVERDICT: CHANGES_REQUESTED",
    );
    assert_eq!(v8.as_deref(), Some("CHANGES_REQUESTED"));
    assert_eq!(b8, 1);
    assert_eq!(w8, 1);

    assert_eq!(aggregate_batch_exit_code(&[0, 0]), 0);
    assert_eq!(aggregate_batch_exit_code(&[0, 2, 14, 13, 4]), 4);
    assert_eq!(aggregate_batch_exit_code(&[6, 7, 3, 5, 2, 14]), 14);

    let huge_batch = BatchDelegateReport {
        batch_id: "batch_big".into(),
        status: "failed".into(),
        exit_code: 2,
        exit_reason: "failed".into(),
        total: 2,
        succeeded: 1,
        failed: 1,
        skipped: 0,
        duration_ms: 100,
        report_path: Some("D:/ws/.mcp-trash/reports/batch_big.json".into()),
        items: (0..10)
            .map(|idx| BatchItemCompact {
                id: format!("item_{idx}"),
                index: idx,
                task_id: Some(format!("task_{idx}")),
                status: "completed".into(),
                exit_code: 0,
                exit_reason: "completed".into(),
                duration_ms: 10,
                report_path: Some(format!("D:/ws/.mcp-trash/reports/task_{idx}.json")),
                summary: Some("S".repeat(1000)),
            })
            .collect(),
    };
    let encoded = serialize_bounded_batch_json(&huge_batch, 3072);
    assert!(encoded.len() <= 3072, "len={}", encoded.len());
    let val: Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(val["batch_id"], "batch_big");
    assert_eq!(val["exit_code"], 2);
}

#[test]
fn parses_and_clamps_ready_timeout_secs() {
    use super::watchdog::parse_ready_timeout_secs;
    assert_eq!(parse_ready_timeout_secs(None), 60);
    assert_eq!(parse_ready_timeout_secs(Some("")), 60);
    assert_eq!(parse_ready_timeout_secs(Some("invalid")), 60);
    assert_eq!(parse_ready_timeout_secs(Some("0")), 1);
    assert_eq!(parse_ready_timeout_secs(Some("45")), 45);
    assert_eq!(parse_ready_timeout_secs(Some("999")), 300);
}

#[test]
fn health_response_is_busy_checks_task_inflight_and_lease() {
    use super::session::HealthResponse;

    let idle: HealthResponse = serde_json::from_value(json!({
        "status": "ok",
        "delegate": true,
        "root": "/tmp/ws",
        "active_task_id": null,
        "in_flight_calls": 0,
        "isolation_lease": null
    }))
    .unwrap();
    assert!(!idle.is_busy());

    let with_task: HealthResponse = serde_json::from_value(json!({
        "status": "ok",
        "delegate": true,
        "active_task_id": "task_123",
        "in_flight_calls": 0
    }))
    .unwrap();
    assert!(with_task.is_busy());

    let with_inflight: HealthResponse = serde_json::from_value(json!({
        "status": "ok",
        "delegate": true,
        "active_task_id": null,
        "in_flight_calls": 1
    }))
    .unwrap();
    assert!(with_inflight.is_busy());

    let with_lease: HealthResponse = serde_json::from_value(json!({
        "status": "ok",
        "delegate": true,
        "active_task_id": null,
        "in_flight_calls": 0,
        "isolation_lease": { "task_id": "task_999" }
    }))
    .unwrap();
    assert!(with_lease.is_busy());
}

#[tokio::test]
async fn wait_for_gateway_idle_polls_health_until_free_or_times_out() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use axum::{Json, Router, routing::get};

    use super::watchdog::wait_for_gateway_idle;

    let polls = Arc::new(AtomicUsize::new(0));
    let polls_srv = Arc::clone(&polls);
    let always_busy = Arc::new(AtomicBool::new(false));
    let always_busy_srv = Arc::clone(&always_busy);
    let app = Router::new().route(
        "/health",
        get(move || {
            let polls = Arc::clone(&polls_srv);
            async move {
                let n = polls.fetch_add(1, Ordering::SeqCst);
                let active = if n < 2 || always_busy_srv.load(Ordering::SeqCst) {
                    Some("task_active")
                } else {
                    None
                };
                Json(json!({
                    "status": "ok",
                    "delegate": true,
                    "root": "/tmp/ws",
                    "active_task_id": active,
                    "in_flight_calls": 0,
                    "isolation_lease": null
                }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let err = DelegateError::new(
        DelegateErrorKind::WorkspaceConflict,
        "failed to submit task: HTTP 409",
    );
    let health = wait_for_gateway_idle(
        port,
        Instant::now() + Duration::from_secs(2),
        Duration::from_millis(15),
        err.clone(),
    )
    .await
    .unwrap();
    assert!(!health.is_busy());
    assert!(polls.load(Ordering::SeqCst) >= 3);

    // Timeout case: pin the server busy so it cannot free up before the deadline.
    always_busy.store(true, Ordering::SeqCst);
    let timed_out = wait_for_gateway_idle(
        port,
        Instant::now() + Duration::from_millis(25),
        Duration::from_millis(10),
        err,
    )
    .await
    .unwrap_err();
    assert_eq!(timed_out.kind, DelegateErrorKind::WorkspaceConflict);

    server.abort();
}

#[tokio::test]
async fn prepare_delegate_queues_on_409_switches_workspace_and_submits() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::{
        Json, Router,
        http::StatusCode,
        routing::{get, post},
    };

    use super::watchdog::prepare_delegate_with_poll_interval;

    let ws_a = tempfile::tempdir().unwrap();
    let ws_b = tempfile::tempdir().unwrap();
    let ws_a_str = ws_a.path().display().to_string();
    let ws_b_str = ws_b.path().display().to_string();

    let health_polls = Arc::new(AtomicUsize::new(0));
    let ws_switched = Arc::new(AtomicBool::new(false));
    let task_attempts = Arc::new(AtomicUsize::new(0));

    let hp = Arc::clone(&health_polls);
    let sw1 = Arc::clone(&ws_switched);
    let sw2 = Arc::clone(&ws_switched);
    let sw3 = Arc::clone(&ws_switched);
    let ta = Arc::clone(&task_attempts);
    let ws_a_h = ws_a_str.clone();
    let ws_b_h = ws_b_str.clone();
    let ws_a_g = ws_a_str.clone();
    let ws_b_g = ws_b_str.clone();
    let ws_b_p = ws_b_str.clone();
    let ws_b_t = ws_b_str.clone();

    let gateway_app = Router::new()
        .route(
            "/health",
            get(move || {
                let hp = Arc::clone(&hp);
                let sw = Arc::clone(&sw1);
                let ws_a = ws_a_h.clone();
                let ws_b = ws_b_h.clone();
                async move {
                    let n = hp.fetch_add(1, Ordering::SeqCst);
                    // Busy on initial check and first wait poll, idle from poll #2 onward.
                    let active = if n < 2 { Some("task_prev") } else { None };
                    let root = if sw.load(Ordering::SeqCst) {
                        ws_b
                    } else {
                        ws_a
                    };
                    Json(json!({
                        "status": "ok",
                        "delegate": true,
                        "redaction": false,
                        "root": root,
                        "active_task_id": active,
                        "in_flight_calls": 0,
                        "isolation_lease": null
                    }))
                }
            }),
        )
        .route(
            "/local/workspace",
            get(move || {
                let sw = Arc::clone(&sw2);
                let ws_a = ws_a_g.clone();
                let ws_b = ws_b_g.clone();
                async move {
                    let root = if sw.load(Ordering::SeqCst) {
                        ws_b
                    } else {
                        ws_a
                    };
                    Json(json!({
                        "root": root,
                        "read_roots": [],
                        "protected_paths": [],
                        "unrestricted_fs": false,
                        "redaction_enabled": false,
                        "custom_redaction_patterns": []
                    }))
                }
            })
            .post(move || {
                let sw = Arc::clone(&sw3);
                let ws_b = ws_b_p.clone();
                let hp_now = Arc::clone(&health_polls);
                async move {
                    if hp_now.load(Ordering::SeqCst) < 2 {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({
                                "error": "workspace_busy",
                                "message": "cannot switch workspace while task task_prev is active",
                                "active_task_id": "task_prev"
                            })),
                        );
                    }
                    sw.store(true, Ordering::SeqCst);
                    (StatusCode::OK, Json(json!({ "root": ws_b })))
                }
            }),
        )
        .route("/local/models/cooldowns", get(|| async { Json(json!({})) }))
        .route(
            "/local/tasks",
            post(move || {
                let ta = Arc::clone(&ta);
                let ws_b = ws_b_t.clone();
                async move {
                    let attempt = ta.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({
                                "error": "workspace_conflict",
                                "message": "another task briefly held the slot"
                            })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "task_id": "task_queued_2",
                            "seq": 1,
                            "root": ws_b
                        })),
                    )
                }
            }),
        );

    let cdp_app = Router::new().route(
        "/json/list",
        get(|| async {
            Json(json!([{
                "id": "tab_1",
                "type": "page",
                "title": "Google Gemini",
                "url": "https://gemini.google.com/app",
                "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/tab_1"
            }]))
        }),
    );

    let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_port = gw_listener.local_addr().unwrap().port();
    let gw_server = tokio::spawn(async move {
        axum::serve(gw_listener, gateway_app).await.unwrap();
    });

    let cdp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdp_port = cdp_listener.local_addr().unwrap().port();
    let cdp_server = tokio::spawn(async move {
        axum::serve(cdp_listener, cdp_app).await.unwrap();
    });

    let opts = DelegateOptions {
        prompt: "Queued task".into(),
        constraints: vec![],
        acceptance_criteria: vec![],
        acceptance_commands: vec![],
        acceptance_cwd: None,
        acceptance_timeout_sec: 180,
        max_acceptance_retries: 3,
        template: None,
        context_files: vec![],
        attachments: vec![],
        attach_any: false,
        review_feedback: None,
        port: gw_port,
        cdp_port,
        mention: None,
        ui_mode: None,
        web_model_candidates: vec![],
        continue_chat: false,
        force: false,
        wait_if_busy_sec: 5,
        timeout_sec: 60,
        wait_for_approval: false,
        approval_timeout_sec: 60,
        cache_ttl_sec: 0,
        nudge_once: false,
        allow_text_sentinel: false,
        format: OutputFormat::Json,
        selectors_path: None,
        workspace: Some(ws_b.path().to_path_buf()),
        report_path: None,
        max_stdout_bytes: 16384,
        cross_review: false,
        review_model_candidates: vec![],
        review_timeout_sec: 60,
        fail_on_review_blocker: false,
        persist_session: false,
        batch_id: None,
        batch_index: None,
        allowed_write_globs: vec![],
        forbidden_paths: vec![],
        managed: None,
        detach: false,
        lease_owner: None,
    };

    let prepared = prepare_delegate_with_poll_interval(opts, Duration::from_millis(15))
        .await
        .unwrap();
    assert_eq!(prepared.submitted.task_id, "task_queued_2");
    assert!(ws_switched.load(Ordering::SeqCst));
    assert_eq!(task_attempts.load(Ordering::SeqCst), 2);

    gw_server.abort();
    cdp_server.abort();
}

#[test]
fn select_stale_gemini_tab_ids_prunes_only_excess_history_chats() {
    use super::session::{parse_max_gemini_history_tabs, select_stale_gemini_tab_ids};
    use crate::cdp::CdpTarget;

    assert_eq!(parse_max_gemini_history_tabs(None), 2);
    assert_eq!(parse_max_gemini_history_tabs(Some("0")), 0);
    assert_eq!(parse_max_gemini_history_tabs(Some("4")), 4);
    assert_eq!(parse_max_gemini_history_tabs(Some("bad")), 2);

    let tab = |id: &str, url: &str| CdpTarget {
        id: id.into(),
        target_type: "page".into(),
        title: "Gemini".into(),
        url: url.into(),
        web_socket_debugger_url: Some(format!("ws://127.0.0.1:9222/devtools/page/{id}")),
    };

    let targets = vec![
        tab("fresh", "https://gemini.google.com/app"),
        tab("other", "https://example.com"),
        tab("chat1", "https://gemini.google.com/app/aaa111"),
        tab("chat2", "https://gemini.google.com/app/bbb222"),
        tab("chat3", "https://gemini.google.com/app/ccc333"),
        tab("chat4", "https://gemini.google.com/app/ddd444"),
    ];

    // Keep 2 most recent chats, never touch fresh `/app`, non-Gemini, or protected chat3.
    let stale = select_stale_gemini_tab_ids(&targets, Some("chat3"), 2);
    assert_eq!(stale, vec!["chat4"]);

    // Without protection, closes chat3 and chat4.
    let stale_unprotected = select_stale_gemini_tab_ids(&targets, None, 2);
    assert_eq!(stale_unprotected, vec!["chat3", "chat4"]);

    // max_keep=0 disables pruning.
    assert!(select_stale_gemini_tab_ids(&targets, None, 0).is_empty());
}

#[test]
fn parses_wait_for_approval_flag_and_env() {
    assert!(parse_wait_for_approval(true, None));
    assert!(parse_wait_for_approval(true, Some("0")));
    assert!(parse_wait_for_approval(false, Some("1")));
    assert!(parse_wait_for_approval(false, Some("true")));
    assert!(parse_wait_for_approval(false, Some(" YES ")));
    assert!(!parse_wait_for_approval(false, None));
    assert!(!parse_wait_for_approval(false, Some("0")));
    assert!(!parse_wait_for_approval(false, Some("false")));
}
