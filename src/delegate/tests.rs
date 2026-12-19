use serde_json::Value;
use tempfile::tempdir;

use super::session::{
    DelegateSession, is_fresh_gemini_app_url, is_gemini_host_url, load_session,
    load_session_for_task, maybe_update_session_chat_url, save_session, save_session_for_task,
};
use super::*;
use crate::task_bus::TaskStatus;

#[test]
fn automatic_task_reasoning_uses_deep_for_complex_work_and_everyday_by_default() {
    assert_eq!(
        TaskReasoning::Auto.resolve("帮我总结这段文字"),
        TaskReasoning::Everyday
    );
    assert_eq!(
        TaskReasoning::Auto.resolve("请做一次安全审计并分析竞态条件的根因"),
        TaskReasoning::Deep
    );
    for prompt in ["深度审计这个项目", "Do a deep audit of this project"] {
        assert_eq!(TaskReasoning::Auto.resolve(prompt), TaskReasoning::Deep);
    }
    assert_eq!(
        TaskReasoning::Auto
            .resolve("Implement a new feature.\n- Update the API\n- Add tests\n- Update docs"),
        TaskReasoning::Deep
    );
}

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
    assert_eq!(GEMINI_APP_URL, "https://gemini.google.com/app?hl=en");
    assert!(is_fresh_gemini_app_url(GEMINI_APP_URL));
}

#[test]
fn gemini_tab_urls_match_normalizes_host_path_fragment_and_hl_query() {
    assert!(gemini_tab_urls_match(
        "https://gemini.google.com/app/abc123?hl=en",
        "https://gemini.google.com/app/abc123",
    ));
    assert!(gemini_tab_urls_match(
        "https://gemini.google.com/app/abc123",
        "https://gemini.google.com/app/abc123?hl=en",
    ));
    assert!(gemini_tab_urls_match(
        "https://gemini.google.com/app/abc123?hl=zh-CN",
        "https://gemini.google.com/app/abc123?hl=en",
    ));
    assert!(gemini_tab_urls_match(
        "https://GEMINI.GOOGLE.COM/app/abc123/#section",
        "https://gemini.google.com/app/abc123",
    ));
    assert!(gemini_tab_urls_match(
        "https://gemini.google.com/u/1/app/abc123?hl=en&foo=1",
        "https://gemini.google.com/u/1/app/abc123",
    ));
    assert!(gemini_tab_urls_match(
        "https://gemini.google.com/u/1/app/abc123?foo=1&hl=en",
        "https://gemini.google.com/u/1/app/abc123?foo=1",
    ));

    assert!(!gemini_tab_urls_match(
        "https://gemini.google.com/app/abc123",
        "https://gemini.google.com/app/def456",
    ));
    assert!(!gemini_tab_urls_match(
        "https://gemini.google.com/app/abc123?foo=1",
        "https://gemini.google.com/app/abc123?foo=2",
    ));
    assert!(!gemini_tab_urls_match(
        "https://example.com/app/abc123",
        "https://gemini.google.com/app/abc123",
    ));
    assert!(!gemini_tab_urls_match(
        "https://gemini.google.com/app/abc123",
        "https://example.com/app/abc123",
    ));
    assert!(!gemini_tab_urls_match(
        "https://gemini.google.com@evil.com/app/abc123",
        "https://gemini.google.com/app/abc123",
    ));
    assert!(!gemini_tab_urls_match(
        "https://gemini.google.com/app/abc123",
        "https://gemini.google.com@evil.com/app/abc123",
    ));
}

#[tokio::test]
async fn select_or_open_leased_tab_attaches_to_matching_tab_url_or_errors_cleanly() {
    use super::session::select_or_open_leased_tab;
    use std::net::TcpListener;

    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let targets = vec![
        CdpTarget {
            id: "TAB_OTHER".into(),
            target_type: "page".into(),
            title: "Other".into(),
            url: "https://gemini.google.com/app/secret_other_tab".into(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9222/devtools/page/TAB_OTHER".into()),
        },
        CdpTarget {
            id: "TAB_TARGET".into(),
            target_type: "page".into(),
            title: "Target".into(),
            url: "https://gemini.google.com/app/abc123?hl=en".into(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9222/devtools/page/TAB_TARGET".into()),
        },
    ];
    let selectors = DomSelectors::default();

    let (found, skip_mention, opened_new_tab, lease) = select_or_open_leased_tab(
        port,
        &targets,
        None,
        true,
        Some("https://gemini.google.com/app/abc123"),
        &selectors,
        "t_0123456789abcdef0123456789abcdef",
        None,
        60,
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    assert_eq!(found.id, "TAB_TARGET");
    assert!(skip_mention);
    assert!(!opened_new_tab);
    drop(lease);

    let Err(err) = select_or_open_leased_tab(
        port,
        &targets,
        None,
        true,
        Some("https://gemini.google.com/app/missing999"),
        &selectors,
        "t_fedcba9876543210fedcba9876543210",
        None,
        60,
        Duration::from_secs(30),
    )
    .await
    else {
        panic!("expected missing --tab-url error");
    };
    assert!(err.contains("missing999"), "{err}");
    assert!(
        !err.contains("secret_other_tab"),
        "leaked unrelated tab URL: {err}"
    );
    assert!(!err.contains("abc123"), "leaked unrelated tab URL: {err}");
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
        task_id: None,
        batch_id: None,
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
        None,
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
        None,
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
        None,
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
        None,
    );
    assert_eq!(load_session(dir.path()).unwrap().chat_url, specific);
}

#[test]
fn task_scoped_session_persistence_isolates_tasks_and_validates_host_and_id() {
    assert!(is_gemini_host_url("https://gemini.google.com/app"));
    assert!(is_gemini_host_url(
        "http://gemini.google.com/u/1/app/9f3eb000901ad530"
    ));
    assert!(!is_gemini_host_url("https://example.com/app"));
    assert!(!is_gemini_host_url(
        "https://gemini.google.com@evil.com/app"
    ));
    assert!(!is_gemini_host_url("javascript:alert(1)"));

    let dir = tempdir().unwrap();
    let legacy = DelegateSession {
        target_id: "TAB_LEGACY".into(),
        chat_url: "https://gemini.google.com/app/legacy0000000000".into(),
        mentioned_app: None,
        ui_mode: None,
        web_model: None,
        updated_at: "t0".into(),
        task_id: None,
        batch_id: None,
    };
    save_session(dir.path(), &legacy).unwrap();

    // Task-scoped load must NEVER fall back to legacy delegate-session.json.
    assert!(load_session_for_task(dir.path(), "t_3333").is_none());

    let sess_a = DelegateSession {
        target_id: "TAB_A".into(),
        chat_url: "https://gemini.google.com/app/aaaaaaaaaaaaaaaa".into(),
        mentioned_app: Some("MY".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Hydrogen".into()),
        updated_at: "t1".into(),
        task_id: Some("t_1111".into()),
        batch_id: Some("batch_1".into()),
    };
    let sess_b = DelegateSession {
        target_id: "TAB_B".into(),
        chat_url: "https://gemini.google.com/app/bbbbbbbbbbbbbbbb".into(),
        mentioned_app: Some("MY".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Neon".into()),
        updated_at: "t2".into(),
        task_id: Some("t_2222".into()),
        batch_id: Some("batch_1".into()),
    };
    save_session_for_task(dir.path(), "t_1111", &sess_a).unwrap();
    save_session_for_task(dir.path(), "t_2222", &sess_b).unwrap();

    let loaded_a = load_session_for_task(dir.path(), "t_1111").unwrap();
    let loaded_b = load_session_for_task(dir.path(), "t_2222").unwrap();
    assert_eq!(loaded_a.target_id, "TAB_A");
    assert_eq!(loaded_a.chat_url, sess_a.chat_url);
    assert_eq!(loaded_b.target_id, "TAB_B");
    assert_eq!(loaded_b.chat_url, sess_b.chat_url);

    // Rejects non-gemini.google.com URLs.
    let bad_url = DelegateSession {
        chat_url: "https://evil.example.com/app/1234".into(),
        ..sess_a.clone()
    };
    assert!(save_session_for_task(dir.path(), "t_4444", &bad_url).is_err());

    // Rejects invalid task IDs.
    for bad_id in ["", "../escape", "bad-id", "t_../x"] {
        assert!(save_session_for_task(dir.path(), bad_id, &sess_a).is_err());
        assert!(load_session_for_task(dir.path(), bad_id).is_none());
    }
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
        retry_after_sec: Some(120),
        report_error: None,
        status: "failed".into(),
        exit_code: 2,
        exit_reason: "failed".into(),
        total: 2,
        succeeded: 1,
        failed: 1,
        skipped: 0,
        duration_ms: 100,
        max_parallel: 1,
        base_head: None,
        paused_reason: None,
        checkpoint_path: None,
        report_path: Some("D:/ws/.mcp-trash/reports/batch_big.json".into()),
        items: (0..10)
            .map(|idx| BatchItemCompact {
                id: format!("item_{idx}"),
                retry_after_sec: None,
                prompt_truncated_bytes: 0,
                model_source: String::new(),
                index: idx,
                task_id: Some(format!("task_{idx}")),
                status: "completed".into(),
                exit_code: 0,
                exit_reason: "completed".into(),
                duration_ms: 10,
                report_path: Some(format!("D:/ws/.mcp-trash/reports/task_{idx}.json")),
                summary: Some("S".repeat(1000)),
                target_id: None,
                isolation_branch: None,
                backend: None,
                api_model: None,
                escalated_from: None,
                acceptance_passed: None,
                git_diff_stat: None,
                prompt_tokens: None,
                completion_tokens: None,
                commit_sha: None,
                send_phase: None,
                artifact_status: None,
                retained_worktree: None,
                metrics: Default::default(),
            })
            .collect(),
        metrics: Default::default(),
    };
    for cap in [39, 119, 241, 512] {
        let small = serialize_bounded_batch_json(&huge_batch, cap);
        assert!(small.len() <= cap);
        assert_eq!(
            serde_json::from_str::<Value>(&small).unwrap()["exit_code"],
            2
        );
    }
    assert_eq!(aggregate_batch_exit_code(&[2, 6, 15]), 15);
    assert_eq!(aggregate_batch_exit_code(&[4, 15]), 4);
    let encoded = serialize_bounded_batch_json(&huge_batch, 3072);
    assert!(encoded.len() <= 3072, "len={}", encoded.len());
    let val: Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(val["batch_id"], "batch_big");
    assert_eq!(val["retry_after_sec"], 120);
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

fn sample_task(id: &str) -> BatchTaskItem {
    BatchTaskItem {
        id: Some(id.to_owned()),
        prompt: Some(format!("Do work for {id}")),
        ..Default::default()
    }
}

#[test]
fn batch_context_files_merge_defaults_override_per_item_and_reject_escapes() {
    use std::fs;

    let temp = tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/default.rs"), "pub const DEFAULT: u8 = 1;\n").unwrap();
    fs::write(root.join("src/item.rs"), "pub const ITEM: u8 = 2;\n").unwrap();

    let mut one = sample_task("one");
    one.template = Some(TaskTemplate::Recon);
    let mut two = sample_task("two");
    two.template = Some(TaskTemplate::Recon);
    two.context_files = Some(vec![
        root.join("src/item.rs").to_string_lossy().into_owned(),
    ]);
    let mut three = sample_task("three");
    three.template = Some(TaskTemplate::Recon);
    three.context_files = Some(Vec::new());
    let prepared = prepare_batch_submission(
        BatchManifest {
            defaults: BatchDefaults {
                context_files: vec!["src/default.rs".into()],
                ..Default::default()
            },
            tasks: vec![one, two, three],
            ..Default::default()
        },
        Some(1),
        None,
        false,
        &root,
    )
    .unwrap();
    let tasks = &prepared.manifest.tasks;
    assert_eq!(
        tasks[0].workspace.as_deref(),
        Some(std::fs::canonicalize(&root).unwrap().as_path())
    );
    assert_eq!(
        tasks[0].context_files.as_deref(),
        Some(&["src/default.rs".to_owned()][..])
    );
    assert_eq!(
        tasks[1].context_files.as_deref(),
        Some(&["src/item.rs".to_owned()][..])
    );
    assert_eq!(tasks[2].context_files.as_deref(), Some(&[][..]));

    let mut escaped = sample_task("escaped");
    escaped.template = Some(TaskTemplate::Recon);
    escaped.context_files = Some(vec!["../outside.rs".into()]);
    let error = prepare_batch_submission(
        BatchManifest {
            tasks: vec![escaped],
            ..Default::default()
        },
        Some(1),
        None,
        false,
        &root,
    )
    .unwrap_err();
    assert!(error.contains("unsafe component"), "{error}");

    let mut raw_acceptance = sample_task("command");
    raw_acceptance.acceptance = vec!["echo arbitrary shell".into()];
    let error = prepare_batch_submission(
        BatchManifest {
            tasks: vec![raw_acceptance],
            ..Default::default()
        },
        Some(1),
        None,
        false,
        &root,
    )
    .unwrap_err();
    assert!(error.contains("operator-configured preset"), "{error}");
}

#[test]
fn batch_submit_rejects_preset_bypasses_and_attach_any() {
    use std::fs;

    let temp = tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    for command in [" preset:check && echo pwn", "preset:", "\tpreset:foo"] {
        let mut task = sample_task("preset");
        task.template = Some(TaskTemplate::Recon);
        task.acceptance = vec![command.into()];
        let error = prepare_batch_submission(
            BatchManifest {
                tasks: vec![task],
                ..Default::default()
            },
            Some(1),
            None,
            false,
            &root,
        )
        .unwrap_err();
        assert!(
            error.contains("preset"),
            "command={command:?}, error={error}"
        );
    }

    let mut defaults_attach = sample_task("defaults_attach");
    defaults_attach.template = Some(TaskTemplate::Recon);
    let error = prepare_batch_submission(
        BatchManifest {
            defaults: BatchDefaults {
                attach_any: Some(true),
                ..Default::default()
            },
            tasks: vec![defaults_attach],
            ..Default::default()
        },
        Some(1),
        None,
        false,
        &root,
    )
    .unwrap_err();
    assert!(error.contains("attach_any"), "{error}");

    let mut item_attach = sample_task("item_attach");
    item_attach.template = Some(TaskTemplate::Recon);
    item_attach.attach_any = Some(true);
    let error = prepare_batch_submission(
        BatchManifest {
            tasks: vec![item_attach],
            ..Default::default()
        },
        Some(1),
        None,
        false,
        &root,
    )
    .unwrap_err();
    assert!(error.contains("attach_any"), "{error}");
}

#[test]
fn batch_context_planning_rejects_directory_and_outside_absolute_path() {
    use std::fs;

    let temp = tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir_all(root.join("dir")).unwrap();
    let outside = temp.path().join("outside.txt");
    fs::write(&outside, "secret").unwrap();

    let mut directory = sample_task("directory");
    directory.template = Some(TaskTemplate::Recon);
    directory.context_files = Some(vec!["dir".into()]);
    let error = prepare_batch_submission(
        BatchManifest {
            tasks: vec![directory],
            ..Default::default()
        },
        Some(1),
        None,
        false,
        &root,
    )
    .unwrap_err();
    assert!(error.contains("not a regular file"), "{error}");

    let mut escaped = sample_task("outside");
    escaped.template = Some(TaskTemplate::Recon);
    escaped.context_files = Some(vec![outside.to_string_lossy().into_owned()]);
    let error = prepare_batch_submission(
        BatchManifest {
            tasks: vec![escaped],
            ..Default::default()
        },
        Some(1),
        None,
        false,
        &root,
    )
    .unwrap_err();
    assert!(error.contains("outside or unavailable"), "{error}");
}

#[test]
fn resume_fallback_copies_mcp_heartbeat_metrics() {
    let mut report = DelegateReport::default();
    super::batch::copy_heartbeat_metrics(
        &mut report,
        &crate::task_bus::McpHeartbeat {
            total_calls_for_task: 7,
            total_tool_duration_ms: 1234,
            ..Default::default()
        },
    );
    assert_eq!(report.mcp_tool_calls, 7);
    assert_eq!(report.metrics.mcp_tool_calls, 7);
    assert_eq!(report.metrics.mcp_tool_time_ms, 1234);
}

#[cfg(unix)]
#[test]
fn batch_context_planning_rejects_symlink_escape() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let outside = temp.path().join("outside.txt");
    fs::write(&outside, "secret outside context").unwrap();
    symlink(&outside, root.join("escape.txt")).unwrap();
    let mut task = sample_task("escape");
    task.template = Some(TaskTemplate::Recon);
    task.context_files = Some(vec!["escape.txt".into()]);
    let error = prepare_batch_submission(
        BatchManifest {
            tasks: vec![task],
            ..Default::default()
        },
        Some(1),
        None,
        false,
        &root,
    )
    .unwrap_err();
    assert!(error.contains("outside or unavailable"), "{error}");
}

#[test]
fn batch_preflight_rejects_invalid_v2_manifests() {
    use super::batch::validate_and_plan_manifest;
    use std::path::Path;

    let plan_err = |manifest: BatchManifest, cli_max_parallel: Option<usize>| {
        validate_and_plan_manifest(
            manifest,
            cli_max_parallel,
            None,
            false,
            false,
            false,
            Path::new("."),
            0,
        )
        .unwrap_err()
    };

    // max_parallel = 0 fails, MAX_PARALLEL_LIMIT (8) succeeds, and MAX_PARALLEL_LIMIT + 1 fails
    let m0 = BatchManifest {
        max_parallel: Some(0),
        tasks: vec![sample_task("a")],
        ..Default::default()
    };
    assert!(plan_err(m0, None).contains("max_parallel"));
    let m_max = BatchManifest {
        tasks: vec![sample_task("a")],
        ..Default::default()
    };
    let ok_plan = validate_and_plan_manifest(
        m_max,
        Some(MAX_PARALLEL_LIMIT),
        None,
        false,
        false,
        false,
        Path::new("."),
        0,
    )
    .expect("MAX_PARALLEL_LIMIT should be accepted");
    assert_eq!(ok_plan.max_parallel, 8);
    let m_over = BatchManifest {
        tasks: vec![sample_task("a")],
        ..Default::default()
    };
    assert!(plan_err(m_over, Some(MAX_PARALLEL_LIMIT + 1)).contains("max_parallel"));

    // Duplicate task IDs
    let dup = BatchManifest {
        tasks: vec![sample_task("dup"), sample_task("dup")],
        ..Default::default()
    };
    assert!(plan_err(dup, None).contains("duplicate task id"));

    // Missing depends_on target
    let mut missing_dep_task = sample_task("b");
    missing_dep_task.depends_on = vec!["nonexistent".into()];
    let missing_dep = BatchManifest {
        tasks: vec![sample_task("a"), missing_dep_task],
        ..Default::default()
    };
    assert!(plan_err(missing_dep, None).contains("unknown task"));

    // Cycle in depends_on
    let mut cyc_a = sample_task("a");
    cyc_a.depends_on = vec!["b".into()];
    let mut cyc_b = sample_task("b");
    cyc_b.depends_on = vec!["a".into()];
    let cycle = BatchManifest {
        tasks: vec![cyc_a, cyc_b],
        ..Default::default()
    };
    assert!(plan_err(cycle, None).contains("cycle"));

    // Conflicting access: read_only + template: build
    let mut ro_build = sample_task("ro");
    ro_build.access = Some(TaskAccess::ReadOnly);
    ro_build.template = Some(TaskTemplate::Build);
    let m_ro = BatchManifest {
        tasks: vec![ro_build],
        ..Default::default()
    };
    assert!(plan_err(m_ro, None).contains("read_only"));

    // mode: continue under max_parallel > 1
    let mut cont = sample_task("c");
    cont.mode = Some("continue".into());
    let m_cont = BatchManifest {
        max_parallel: Some(2),
        tasks: vec![cont],
        ..Default::default()
    };
    assert!(plan_err(m_cont, None).contains("continue"));

    // isolate: false on write task under max_parallel > 1
    let mut no_iso = sample_task("w");
    no_iso.isolate = Some(false);
    let m_iso = BatchManifest {
        max_parallel: Some(2),
        tasks: vec![no_iso],
        ..Default::default()
    };
    assert!(plan_err(m_iso, None).contains("isolate=false"));

    // Overlapping explicit allow_write on ungrouped parallel write tasks
    let mut w1 = sample_task("w1");
    w1.allow_write = vec!["src/delegate/batch.rs".into()];
    let mut w2 = sample_task("w2");
    w2.allow_write = vec!["./src/delegate/batch.rs".into()];
    let m_overlap = BatchManifest {
        max_parallel: Some(2),
        tasks: vec![w1.clone(), w2.clone()],
        ..Default::default()
    };
    assert!(plan_err(m_overlap, None).contains("overlapping allow_write"));

    // Adding a shared exclusive_group resolves the overlap cleanly.
    let mut w1_g = w1.clone();
    w1_g.exclusive_group = Some("delegate".into());
    let mut w2_g = w2.clone();
    w2_g.exclusive_group = Some("delegate".into());
    let ok_grouped = validate_and_plan_manifest(
        BatchManifest {
            max_parallel: Some(2),
            tasks: vec![w1_g, w2_g],
            ..Default::default()
        },
        None,
        None,
        false,
        false,
        false,
        Path::new("."),
        0,
    );
    assert!(ok_grouped.is_ok());

    // Adding depends_on also resolves the overlap cleanly.
    let mut w2_dep = w2;
    w2_dep.depends_on = vec!["w1".into()];
    let ok_dep = validate_and_plan_manifest(
        BatchManifest {
            max_parallel: Some(2),
            tasks: vec![w1, w2_dep],
            ..Default::default()
        },
        None,
        None,
        false,
        false,
        false,
        Path::new("."),
        0,
    );
    assert!(ok_dep.is_ok());
}

#[test]
fn bounded_batch_json_preserves_critical_items_ahead_of_completed() {
    let mut items: Vec<BatchItemCompact> = (0..8)
        .map(|idx| BatchItemCompact {
            id: format!("ok_{idx}"),
            index: idx,
            task_id: Some(format!("task_ok_{idx}")),
            status: "completed".into(),
            exit_code: 0,
            exit_reason: "completed".into(),
            duration_ms: 10,
            report_path: Some(format!("/tmp/reports/ok_{idx}.json")),
            summary: Some("A".repeat(200)),
            retry_after_sec: None,
            prompt_truncated_bytes: 0,
            model_source: "automatic".into(),
            target_id: None,
            isolation_branch: None,
                backend: None,
                api_model: None,
                escalated_from: None,
                acceptance_passed: None,
                git_diff_stat: None,
                prompt_tokens: None,
                completion_tokens: None,
            commit_sha: None,
            send_phase: Some("sent".into()),
            artifact_status: None,
            retained_worktree: None,
            metrics: Default::default(),
        })
        .collect();
    items.push(BatchItemCompact {
        id: "unknown_send".into(),
        index: 8,
        task_id: Some("task_unk".into()),
        status: "completed".into(),
        exit_code: 0,
        exit_reason: "completed".into(),
        duration_ms: 15,
        report_path: None,
        summary: Some("send state unknown warning".into()),
        retry_after_sec: None,
        prompt_truncated_bytes: 0,
        model_source: "automatic".into(),
        target_id: None,
        isolation_branch: None,
                backend: None,
                api_model: None,
                escalated_from: None,
                acceptance_passed: None,
                git_diff_stat: None,
                prompt_tokens: None,
                completion_tokens: None,
        commit_sha: None,
        send_phase: Some("send_state_unknown".into()),
        artifact_status: None,
        retained_worktree: None,
        metrics: Default::default(),
    });
    items.push(BatchItemCompact {
        id: "retained_wt".into(),
        index: 9,
        task_id: Some("task_wt".into()),
        status: "completed".into(),
        exit_code: 0,
        exit_reason: "completed".into(),
        duration_ms: 20,
        report_path: None,
        summary: Some("worktree retained".into()),
        retry_after_sec: None,
        prompt_truncated_bytes: 0,
        model_source: "automatic".into(),
        target_id: None,
        isolation_branch: Some("gemlatch/task_wt".into()),
                backend: None,
                api_model: None,
                escalated_from: None,
                acceptance_passed: None,
                git_diff_stat: None,
                prompt_tokens: None,
                completion_tokens: None,
        commit_sha: None,
        send_phase: Some("sent".into()),
        artifact_status: Some("preserved".into()),
        retained_worktree: Some("/tmp/wt/task_wt".into()),
        metrics: Default::default(),
    });

    let report = BatchDelegateReport {
        batch_id: "batch_crit".into(),
        status: "partial".into(),
        exit_code: 2,
        exit_reason: "failed".into(),
        total: items.len(),
        succeeded: 8,
        failed: 2,
        skipped: 0,
        duration_ms: 100,
        max_parallel: 2,
        base_head: Some("a".repeat(40)),
        paused_reason: Some("rate_limited".into()),
        checkpoint_path: Some("/tmp/batches/batch_crit.json".into()),
        report_path: None,
        items,
        retry_after_sec: Some(60),
        report_error: None,
        metrics: Default::default(),
    };

    // Tight cap that forces dropping ordinary completed items while retaining both critical items.
    let encoded = serialize_bounded_batch_json(&report, 950);
    assert!(encoded.len() <= 950, "len={}", encoded.len());
    let val: Value = serde_json::from_str(&encoded).unwrap();
    let kept_ids: Vec<&str> = val["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["id"].as_str())
        .collect();
    assert!(
        kept_ids.contains(&"unknown_send"),
        "expected unknown_send in {kept_ids:?}"
    );
    assert!(
        kept_ids.contains(&"retained_wt"),
        "expected retained_wt in {kept_ids:?}"
    );
    assert!(
        kept_ids.len() < 10,
        "expected ordinary completed items to be dropped first, got {kept_ids:?}"
    );
}

#[test]
fn batch_preflight_detects_nested_and_wildcard_allow_write_overlaps() {
    use super::batch::{validate_and_plan_manifest, write_patterns_overlap};
    use std::path::Path;

    assert!(write_patterns_overlap("docs/**", "docs/api/**"));
    assert!(write_patterns_overlap("docs/**", "docs/api/readme.md"));
    assert!(write_patterns_overlap("src/*", "src/main.rs"));
    assert!(write_patterns_overlap(
        "src/delegate/**",
        "src/delegate/batch.rs"
    ));
    assert!(write_patterns_overlap("./src\\*", "src/main.rs"));
    assert!(write_patterns_overlap("**/*", "docs/api/readme.md"));
    assert!(write_patterns_overlap("*", "src/main.rs"));
    assert!(!write_patterns_overlap("docs/api/**", "docs/guide/**"));
    assert!(!write_patterns_overlap("src/*.rs", "src/README.md"));

    let plan_result = |manifest: BatchManifest| {
        validate_and_plan_manifest(manifest, None, None, false, false, false, Path::new("."), 0)
    };

    // Nested wildcard overlap: docs/** vs docs/api/**
    let mut d1 = sample_task("d1");
    d1.allow_write = vec!["docs/**".into()];
    let mut d2 = sample_task("d2");
    d2.allow_write = vec!["docs/api/**".into()];
    let err_docs = plan_result(BatchManifest {
        max_parallel: Some(2),
        tasks: vec![d1.clone(), d2.clone()],
        ..Default::default()
    })
    .unwrap_err();
    assert!(err_docs.contains("overlapping allow_write"), "{err_docs}");

    // Single-level wildcard overlap: src/* vs src/main.rs
    let mut s1 = sample_task("s1");
    s1.allow_write = vec!["src/*".into()];
    let mut s2 = sample_task("s2");
    s2.allow_write = vec!["src/main.rs".into()];
    let err_src = plan_result(BatchManifest {
        max_parallel: Some(2),
        tasks: vec![s1.clone(), s2.clone()],
        ..Default::default()
    })
    .unwrap_err();
    assert!(err_src.contains("overlapping allow_write"), "{err_src}");

    // Disjoint subdirectories are allowed concurrently.
    let mut api = sample_task("api");
    api.allow_write = vec!["docs/api/**".into()];
    let mut guide = sample_task("guide");
    guide.allow_write = vec!["docs/guide/**".into()];
    assert!(
        plan_result(BatchManifest {
            max_parallel: Some(2),
            tasks: vec![api, guide],
            ..Default::default()
        })
        .is_ok()
    );

    // Shared exclusive_group allows overlapping globs.
    let mut d1_g = d1.clone();
    d1_g.exclusive_group = Some("docs-lock".into());
    let mut d2_g = d2.clone();
    d2_g.exclusive_group = Some("docs-lock".into());
    assert!(
        plan_result(BatchManifest {
            max_parallel: Some(2),
            tasks: vec![d1_g, d2_g],
            ..Default::default()
        })
        .is_ok()
    );

    // Explicit depends_on allows overlapping globs.
    let mut s2_dep = s2;
    s2_dep.depends_on = vec!["s1".into()];
    assert!(
        plan_result(BatchManifest {
            max_parallel: Some(2),
            tasks: vec![s1, s2_dep],
            ..Default::default()
        })
        .is_ok()
    );
}

#[test]
fn select_doctor_gemini_tab_prefers_app_over_usage() {
    use crate::cdp::CdpTarget;

    let usage = CdpTarget {
        id: "t1".into(),
        target_type: "page".into(),
        title: "Usage".into(),
        url: "https://gemini.google.com/usage".into(),
        web_socket_debugger_url: None,
    };
    let app = CdpTarget {
        id: "t2".into(),
        target_type: "page".into(),
        title: "Google Gemini".into(),
        url: "https://gemini.google.com/app?hl=en".into(),
        web_socket_debugger_url: None,
    };
    let other = CdpTarget {
        id: "t3".into(),
        target_type: "page".into(),
        title: "Docs".into(),
        url: "https://example.com".into(),
        web_socket_debugger_url: None,
    };

    let chosen = super::select_doctor_gemini_tab(&[&other, &usage, &app]).unwrap();
    assert_eq!(chosen.id, "t2");

    // Falls back to /usage when it is the only Gemini tab open.
    let fallback = super::select_doctor_gemini_tab(&[&other, &usage]).unwrap();
    assert_eq!(fallback.id, "t1");
}
