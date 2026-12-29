#[cfg(test)]
mod mcp_tests {
    use crate::guard::{ExecutionGuard, HARD_TIMEOUT_MS};
    use crate::task_bus::{SubmitTaskRequest, TaskBus, TaskTemplate};
    use crate::tools::{
        AgentTools, CodeSearchArgs, McpServer, acceptance_guard_timeout_ms, tool_definitions,
    };
    use rmcp::ServerHandler;
    use rmcp::model::*;
    use std::fs;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use tempfile::{TempDir, tempdir};
    use tokio_util::sync::CancellationToken;

    fn server() -> (TempDir, McpServer) {
        let directory = tempdir().unwrap();
        // The allowlist must live outside --root; the sandbox root is a subdirectory.
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let core = AgentTools::new(&root, allowlist).unwrap();
        (directory, McpServer::new(core, ExecutionGuard::new()))
    }

    fn server_with_shell() -> (TempDir, McpServer) {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let core = AgentTools::new(&root, allowlist)
            .unwrap()
            .with_shell_exec(true);
        (directory, McpServer::new(core, ExecutionGuard::new()))
    }

    #[test]
    fn json_tool_results_preserve_text_and_expose_structured_content() {
        let success = super::super::ToolOutput::json(
            serde_json::json!({"has_task": true, "task_id": "task_demo"}).to_string(),
        )
        .into_result();
        let success = serde_json::to_value(success).unwrap();
        assert_eq!(success["structuredContent"]["has_task"], true);
        assert_eq!(success["structuredContent"]["task_id"], "task_demo");
        assert!(success["content"][0]["text"].as_str().is_some());
        assert_ne!(success["isError"], true);

        let failure = super::super::ToolOutput::failure("task_id is missing", true).into_result();
        let failure = serde_json::to_value(failure).unwrap();
        assert_eq!(failure["isError"], true);
        assert_eq!(failure["structuredContent"]["error"], "task_id is missing");
        assert!(
            failure["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("task_id is missing")
        );
    }

    #[tokio::test]
    async fn claimed_task_payload_includes_bounded_sanitized_batch_context() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/context.txt"),
            "let token = \"context-value\";\n",
        )
        .unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let bus = std::sync::Arc::new(TaskBus::load(&root).unwrap());
        let core = AgentTools::new(&root, allowlist)
            .unwrap()
            .with_task_bus(bus.clone());
        let task = bus
            .submit_task(SubmitTaskRequest {
                prompt: "Inspect the provided context".into(),
                mode: None,
                constraints: Vec::new(),
                acceptance_criteria: Vec::new(),
                acceptance_commands: Vec::new(),
                acceptance_cwd: None,
                acceptance_timeout_sec: None,
                max_acceptance_retries: None,
                template: None,
                context_files: vec!["src/context.txt".into()],
                allowed_write_globs: Vec::new(),
                forbidden_paths: Vec::new(),
                managed: None,
                lease_owner: None,
                workspace_root: None,
                review_feedback: None,
                base_head: None,
                batch_id: None,
                batch_index: None,
                allow_concurrent: false,
                require_task_id: false,
                force: false,
            })
            .unwrap();
        let response = core.get_pending_task(crate::tools::GetPendingTaskArgs {
            task_id: Some(task.task_id),
        });
        let payload: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(payload["context_files"][0], "src/context.txt");
        assert_eq!(
            payload["context"][0]["text"],
            "let token = \"context-value\";\n"
        );
    }

    #[tokio::test]
    async fn claimed_task_payload_omits_sensitive_batch_context() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".env"), "GEMLATCH_TEST_SECRET=must-not-leak\n").unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let bus = std::sync::Arc::new(TaskBus::load(&root).unwrap());
        let core = AgentTools::new(&root, allowlist)
            .unwrap()
            .with_task_bus(bus.clone());
        let task = bus
            .submit_task(SubmitTaskRequest {
                prompt: "Inspect without leaking sensitive context".into(),
                mode: None,
                constraints: Vec::new(),
                acceptance_criteria: Vec::new(),
                acceptance_commands: Vec::new(),
                acceptance_cwd: None,
                acceptance_timeout_sec: None,
                max_acceptance_retries: None,
                template: Some(TaskTemplate::Recon),
                context_files: vec![".env".into()],
                allowed_write_globs: Vec::new(),
                forbidden_paths: Vec::new(),
                managed: None,
                lease_owner: None,
                workspace_root: None,
                review_feedback: None,
                base_head: None,
                batch_id: None,
                batch_index: None,
                allow_concurrent: false,
                require_task_id: false,
                force: false,
            })
            .unwrap();
        let response = core.get_pending_task(crate::tools::GetPendingTaskArgs {
            task_id: Some(task.task_id),
        });
        assert!(!response.contains("must-not-leak"), "{response}");
        let payload: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert!(
            payload
                .get("context")
                .and_then(|v| v.as_array())
                .is_none_or(Vec::is_empty),
            "{payload}"
        );
        assert_eq!(
            payload["context_omitted"][0]["reason"],
            "missing or unavailable"
        );
    }

    #[tokio::test]
    async fn non_isolated_readonly_task_blocks_mutation_tools_but_keeps_reads_available() {
        use crate::task_bus::{FinalizeTaskRequest, TaskStatus};
        use crate::tools::{
            PatchEdit, RollbackLastArgs, SafePatchArgs, ScopedExecArgs, ShellExecArgs,
        };

        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("note.txt"), "Inspect this read-only content").unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let bus = std::sync::Arc::new(TaskBus::load(&root).unwrap());
        let core = AgentTools::new(&root, allowlist)
            .unwrap()
            .with_shell_exec(true)
            .with_task_bus(bus.clone());
        let cancel = CancellationToken::new();

        for (template, label) in [
            (TaskTemplate::Recon, "recon"),
            (TaskTemplate::Review, "review"),
        ] {
            let mut request: SubmitTaskRequest = serde_json::from_value(serde_json::json!({
                "prompt": "Inspect only",
                "template": label
            }))
            .unwrap();
            request.template = Some(template);
            let task = bus.submit_task(request).unwrap();

            assert!(core.check_mutation().is_err());

            let patch_err = core
                .safe_patch(
                    SafePatchArgs {
                        edits: vec![
                            PatchEdit {
                                path: "note.txt".into(),
                                old_str: "Inspect".into(),
                                new_str: "Mutated".into(),
                                expect: None,
                                expected_sha256: None,
                                create: false,
                            },
                            PatchEdit {
                                path: "new.txt".into(),
                                old_str: String::new(),
                                new_str: "created".into(),
                                expect: None,
                                expected_sha256: None,
                                create: true,
                            },
                        ],
                        verify: None,
                    },
                    cancel.clone(),
                )
                .await;
            assert!(patch_err.starts_with("[ERROR]"), "{patch_err}");
            assert_eq!(
                fs::read_to_string(root.join("note.txt")).unwrap(),
                "Inspect this read-only content"
            );
            assert!(!root.join("new.txt").exists());

            let rollback_err = core.rollback_last(RollbackLastArgs::default()).await;
            assert!(rollback_err.starts_with("[ERROR]"), "{rollback_err}");

            let scoped_err = core
                .scoped_exec(
                    ScopedExecArgs {
                        preset: "cargo_check".into(),
                        args: None,
                        timeout_ms: None,
                        compact: None,
                    },
                    cancel.clone(),
                )
                .await;
            assert!(scoped_err.starts_with("[ERROR]"), "{scoped_err}");

            let shell_err = core
                .shell_exec(
                    ShellExecArgs {
                        command: "echo should_not_run > ran.txt".into(),
                        subpath: None,
                        shell: None,
                        timeout_ms: None,
                        compact: None,
                    },
                    cancel.clone(),
                )
                .await;
            let shell_json: serde_json::Value = serde_json::from_str(&shell_err).unwrap();
            assert!(shell_json["error"].as_str().is_some(), "{shell_err}");
            assert!(!root.join("ran.txt").exists());

            assert!(
                core.code_search(CodeSearchArgs {
                    pattern: "Inspect".into(),
                    subpath: None,
                    glob: None,
                    context: Some(0),
                    max_hits: Some(1),
                })
                .contains("Inspect")
            );

            bus.finalize_task(
                &task.task_id,
                FinalizeTaskRequest {
                    status: TaskStatus::Completed,
                    summary: None,
                    changed_files: vec![],
                    verification: None,
                    blockers: vec![],
                    questions: vec![],
                    risk_points: vec![],
                    abort_inflight: false,
                    approval_card: false,
                    actual_model: None,
                    error_code: None,
                    duration_ms: None,
                    approval_tool: None,
                },
            )
            .unwrap();
        }

        let after_done = core
            .safe_patch(
                SafePatchArgs {
                    edits: vec![PatchEdit {
                        path: "note.txt".into(),
                        old_str: "Inspect".into(),
                        new_str: "Updated".into(),
                        expect: None,
                        expected_sha256: None,
                        create: false,
                    }],
                    verify: None,
                },
                cancel,
            )
            .await;
        assert!(after_done.starts_with("[SNAPSHOT]"), "{after_done}");
    }

    #[test]
    fn safe_mode_hides_shell_exec_and_full_mode_exposes_it() {
        let (_directory, safe) = server();
        assert!(!safe.allow_shell_exec());
        let safe_info = safe.get_info();
        assert_eq!(safe_info.protocol_version, ProtocolVersion::V_2025_11_25);
        assert!(
            safe_info
                .instructions
                .as_deref()
                .unwrap()
                .contains("safe mode")
        );
        assert_eq!(safe.supported_protocol_versions().len(), 2);
        let safe_defs = tool_definitions(false);
        assert_eq!(safe_defs.len(), 9);
        assert_eq!(
            safe_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "code_search",
                "code_context",
                "batch_read",
                "git_diff",
                "safe_patch",
                "scoped_exec",
                "rollback_last",
            ]
        );
        assert!(safe.get_tool("shell_exec").is_none());

        let (_directory, full) = server_with_shell();
        assert!(full.allow_shell_exec());
        assert!(
            full.get_info()
                .instructions
                .as_deref()
                .unwrap()
                .contains("full mode")
        );
        let full_defs = tool_definitions(true);
        assert_eq!(full_defs.len(), 10);
        assert_eq!(
            full_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "code_search",
                "code_context",
                "batch_read",
                "git_diff",
                "safe_patch",
                "scoped_exec",
                "shell_exec",
                "rollback_last",
            ]
        );
        assert!(full.get_tool("shell_exec").is_some());

        for (index, tool) in full_defs.iter().enumerate() {
            let wire = serde_json::to_value(tool).unwrap();
            assert_eq!(wire["annotations"]["readOnlyHint"], index < 5);
            assert_eq!(wire["annotations"]["destructiveHint"], index >= 5);
            assert_eq!(wire["inputSchema"]["type"], "object");
            assert_eq!(wire["inputSchema"]["additionalProperties"], false);
        }
    }

    #[tokio::test]
    async fn safe_mode_rejects_direct_shell_exec_without_executing() {
        let (_directory, server) = server();
        let request = CallToolRequestParams::new("shell_exec");
        let error = server
            .guarded_call(request, CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);
        assert!(
            error.message.contains("shell_exec is disabled"),
            "{error:?}"
        );
        assert_eq!(server.guard.cancel_all(), 0);
    }

    #[tokio::test]
    async fn abort_cancels_guarded_calls_and_cleans_registry() {
        let (_directory, server) = server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let running = server.clone();
        let call = tokio::spawn(async move {
            running
                .guarded_call(
                    CallToolRequestParams::new("workspace_snapshot"),
                    CancellationToken::new(),
                )
                .await
        });
        while server.guard.cancel_all() == 0 {
            tokio::task::yield_now().await;
        }
        let output =
            serde_json::to_value(ServerResult::from(call.await.unwrap().unwrap())).unwrap();
        assert_eq!(output["isError"], true);
        assert!(
            output["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("cancelled")
        );
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[tokio::test]
    async fn dropped_handler_does_not_leak_guard_registration() {
        let (_directory, server) = server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let running = server.clone();
        let call = tokio::spawn(async move {
            running
                .guarded_call(
                    CallToolRequestParams::new("workspace_snapshot"),
                    CancellationToken::new(),
                )
                .await
        });
        while server.next_call.load(Ordering::Relaxed) == 1 {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_mcp_call_can_run_longer_than_the_ordinary_twenty_second_guard() {
        let (_directory, server) = server_with_shell();
        let mut request = CallToolRequestParams::new("shell_exec");
        request.arguments = Some(
            serde_json::from_value(serde_json::json!({
                "command": "Start-Sleep -Seconds 21; [Console]::Write('completed after 20s')",
                // Keep execution above the ordinary 20s guard, with enough
                // allowance for PowerShell startup on a loaded Windows runner.
                "timeout_ms": 60_000,
            }))
            .unwrap(),
        );
        let result = server
            .guarded_call(request, CancellationToken::new())
            .await
            .unwrap();
        let wire = serde_json::to_value(ServerResult::from(result)).unwrap();
        assert_ne!(wire["isError"], true, "{wire}");
        let text = wire["content"][0]["text"].as_str().unwrap();
        let result: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(result["timed_out"], false, "{text}");
        assert_eq!(result["exit_code"], 0, "{text}");
        assert!(
            result["stdout"]
                .as_str()
                .unwrap()
                .contains("completed after 20s")
        );
        assert_eq!(server.guard.cancel_all(), 0);
    }

    #[tokio::test]
    async fn queued_tool_really_times_out_at_twenty_seconds() {
        let (_directory, server) = server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let start = Instant::now();
        let output = tokio::time::timeout(
            Duration::from_secs(25),
            server.guarded_call(
                CallToolRequestParams::new("workspace_snapshot"),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(HARD_TIMEOUT_MS));
        let wire = serde_json::to_value(ServerResult::from(output)).unwrap();
        assert_eq!(wire["isError"], true);
        assert!(
            wire["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("20000")
        );
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[test]
    fn acceptance_guard_timeout_scales_across_multiple_commands_up_to_one_hour() {
        assert_eq!(acceptance_guard_timeout_ms(180, 1), 210_000);
        assert_eq!(acceptance_guard_timeout_ms(300, 3), 930_000);
        assert_eq!(acceptance_guard_timeout_ms(600, 10), 3_600_000);
    }

    #[test]
    fn code_search_unrestricted_applies_relative_glob_outside_sandbox_root() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        let external = directory.path().join("external");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(external.join("nested")).unwrap();
        fs::write(
            external.join("nested/hit.rs"),
            "const TARGET_TOKEN: i32 = 42;\n",
        )
        .unwrap();
        fs::write(
            external.join("nested/skip.txt"),
            "const TARGET_TOKEN: i32 = 99;\n",
        )
        .unwrap();

        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let core = AgentTools::new_with_options(&root, allowlist, true, Vec::new()).unwrap();

        let output = core.code_search(CodeSearchArgs {
            pattern: "TARGET_TOKEN".into(),
            subpath: Some(external.to_string_lossy().into_owned()),
            glob: Some("*.rs".into()),
            context: Some(0),
            max_hits: Some(10),
        });
        assert!(output.contains("hit.rs"), "expected hit.rs in: {output}");
        assert!(
            !output.contains("skip.txt"),
            "unexpected skip.txt in: {output}"
        );
    }

    fn minimal_png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::from(*b"\x89PNG\r\n\x1a\n");
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&[8, 2, 0, 0, 0]);
        out.extend_from_slice(&[0; 4]);
        out
    }

    fn minimal_jpeg(sof_marker: u8, width: u16, height: u16) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
        out.extend_from_slice(&[0xFF, sof_marker, 0x00, 0x0B, 0x08]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9]);
        out
    }

    fn minimal_webp_vp8(width: u16, height: u16) -> Vec<u8> {
        let mut out = vec![0u8; 30];
        out[0..4].copy_from_slice(b"RIFF");
        out[8..12].copy_from_slice(b"WEBP");
        out[12..16].copy_from_slice(b"VP8 ");
        out[23..26].copy_from_slice(&[0x9D, 0x01, 0x2A]);
        out[26..28].copy_from_slice(&(width & 0x3FFF).to_le_bytes());
        out[28..30].copy_from_slice(&(height & 0x3FFF).to_le_bytes());
        out
    }

    fn minimal_webp_vp8l(width: u32, height: u32) -> Vec<u8> {
        let mut out = vec![0u8; 25];
        out[0..4].copy_from_slice(b"RIFF");
        out[8..12].copy_from_slice(b"WEBP");
        out[12..16].copy_from_slice(b"VP8L");
        out[20] = 0x2F;
        let bits = ((width - 1) & 0x3FFF) | (((height - 1) & 0x3FFF) << 14);
        out[21..25].copy_from_slice(&bits.to_le_bytes());
        out
    }

    fn minimal_webp_vp8x(width: u32, height: u32) -> Vec<u8> {
        let mut out = vec![0u8; 30];
        out[0..4].copy_from_slice(b"RIFF");
        out[8..12].copy_from_slice(b"WEBP");
        out[12..16].copy_from_slice(b"VP8X");
        let w = width - 1;
        let h = height - 1;
        out[24] = (w & 0xFF) as u8;
        out[25] = ((w >> 8) & 0xFF) as u8;
        out[26] = ((w >> 16) & 0xFF) as u8;
        out[27] = (h & 0xFF) as u8;
        out[28] = ((h >> 8) & 0xFF) as u8;
        out[29] = ((h >> 16) & 0xFF) as u8;
        out
    }

    fn minimal_gif89a(width: u16, height: u16) -> Vec<u8> {
        let mut out = Vec::from(*b"GIF89a");
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0]);
        out
    }

    #[tokio::test]
    async fn read_image_gating_formats_limits_and_isolation() {
        use crate::sandbox::ReadRootSpec;
        use crate::tools::{
            ReadImageArgs, SafePatchArgs, ToolOptions, WorkspaceSnapshotArgs,
            tool_definitions_with_options,
        };
        use base64::{Engine, engine::general_purpose::STANDARD};

        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        let shots = directory.path().join("shots");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&shots).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();

        // Disabled by default -> omitted from list_tools and rejected with -32601
        assert!(
            tool_definitions_with_options(ToolOptions::default())
                .iter()
                .all(|t| t.name != "read_image")
        );
        let (_dir_safe, safe_server) = server();
        let err = safe_server
            .guarded_call(
                CallToolRequestParams::new("read_image"),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::METHOD_NOT_FOUND);

        // Enabled -> listed with readOnlyHint: true
        let enabled_defs = tool_definitions_with_options(ToolOptions {
            allow_shell_exec: false,
            enable_delegate: false,
            allow_read_image: true,
            readonly_hints_all: false,
        });
        let read_image_def = enabled_defs
            .iter()
            .find(|t| t.name == "read_image")
            .unwrap();
        let wire = serde_json::to_value(read_image_def).unwrap();
        assert_eq!(wire["annotations"]["readOnlyHint"], true);

        let core = AgentTools::new_with_read_options(
            &root,
            &allowlist,
            false,
            vec![allowlist.clone()],
            vec![ReadRootSpec {
                alias: Some("shots".into()),
                path: shots.clone(),
            }],
            false,
        )
        .unwrap()
        .with_read_image(true);

        // Write valid images in both root and @shots
        let png_bytes = minimal_png(320, 240);
        let jpg_sof0 = minimal_jpeg(0xC0, 640, 480);
        let jpg_sof2 = minimal_jpeg(0xC2, 800, 600);
        let webp_vp8 = minimal_webp_vp8(100, 50);
        let webp_vp8l = minimal_webp_vp8l(120, 90);
        let webp_vp8x = minimal_webp_vp8x(1920, 1080);
        let gif_bytes = minimal_gif89a(64, 32);

        fs::write(shots.join("ui.png"), &png_bytes).unwrap();
        fs::write(root.join("base.jpg"), &jpg_sof0).unwrap();
        fs::write(root.join("prog.jpg"), &jpg_sof2).unwrap();
        fs::write(root.join("vp8.webp"), &webp_vp8).unwrap();
        fs::write(root.join("vp8l.webp"), &webp_vp8l).unwrap();
        fs::write(root.join("vp8x.webp"), &webp_vp8x).unwrap();
        fs::write(root.join("anim.gif"), &gif_bytes).unwrap();

        // Large PNG (> 96 KiB base64) to prove bypass of max_response_bytes
        let mut big_png = minimal_png(1024, 1024);
        big_png.resize(120 * 1024, 0xAA);
        fs::write(root.join("big.png"), &big_png).unwrap();

        // Disguised & sensitive files
        fs::write(
            root.join("fake.png"),
            b"<svg xmlns='http://www.w3.org/2000/svg'></svg>",
        )
        .unwrap();
        fs::write(root.join("fake.jpg"), b"<html><body>nope</body></html>").unwrap();
        fs::write(root.join("bmp.bmp"), b"BM\x00\x00\x00\x00").unwrap();
        fs::write(root.join("heic.heic"), b"\x00\x00\x00\x18ftypheic").unwrap();
        fs::write(root.join("plain.txt"), b"hello world").unwrap();
        fs::write(root.join("trunc.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        for sens in [
            ".env",
            ".env.local",
            "id_rsa",
            "cert.pem",
            "secret.key",
            "bundle.p12",
        ] {
            fs::write(shots.join(sens), &png_bytes).unwrap();
        }

        // Verify valid images via MCP server call_tool
        let mcp = McpServer::new(core, ExecutionGuard::new());
        let mut args_map = serde_json::Map::new();
        args_map.insert(
            "path".into(),
            serde_json::Value::String("@shots/ui.png".into()),
        );
        let res = mcp
            .guarded_call(
                CallToolRequestParams::new("read_image").with_arguments(args_map),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let wire_res = serde_json::to_value(ServerResult::from(res)).unwrap();
        assert_eq!(wire_res["isError"], false);
        let content_arr = wire_res["content"].as_array().unwrap();
        assert_eq!(content_arr.len(), 2);
        let meta_text = content_arr[0]["text"].as_str().unwrap();
        assert!(meta_text.contains("@shots/ui.png"), "{meta_text}");
        assert!(meta_text.contains("320x240"), "{meta_text}");
        assert!(meta_text.contains("image/png"), "{meta_text}");
        assert_eq!(content_arr[1]["type"], "image");
        assert_eq!(content_arr[1]["mimeType"], "image/png");
        let b64_data = content_arr[1]["data"].as_str().unwrap();
        assert_eq!(STANDARD.decode(b64_data).unwrap(), png_bytes);

        let cancel = CancellationToken::new();
        let c = mcp.core();
        for (file, expected_mime, expected_dims) in [
            ("base.jpg", "image/jpeg", "640x480"),
            ("prog.jpg", "image/jpeg", "800x600"),
            ("vp8.webp", "image/webp", "100x50"),
            ("vp8l.webp", "image/webp", "120x90"),
            ("vp8x.webp", "image/webp", "1920x1080"),
            ("anim.gif", "image/gif", "64x32"),
            ("big.png", "image/png", "1024x1024"),
        ] {
            let blocks = c
                .read_image_inner(
                    ReadImageArgs {
                        path: file.into(),
                        max_bytes: None,
                        ocr: None,
                    },
                    &cancel,
                )
                .unwrap();
            assert_eq!(blocks.len(), 2);
            let meta_val = serde_json::to_value(&blocks[0]).unwrap();
            let meta = meta_val["text"].as_str().unwrap();
            assert!(meta.contains(expected_mime), "{file}: {meta}");
            assert!(meta.contains(expected_dims), "{file}: {meta}");
        }

        // Reject disguised, unsupported, truncated, and sensitive files
        for bad in [
            "fake.png",
            "fake.jpg",
            "bmp.bmp",
            "heic.heic",
            "plain.txt",
            "trunc.png",
            "@shots/.env",
            "@shots/.env.local",
            "@shots/id_rsa",
            "@shots/cert.pem",
            "@shots/secret.key",
            "@shots/bundle.p12",
        ] {
            assert!(
                c.read_image_inner(
                    ReadImageArgs {
                        path: bad.into(),
                        max_bytes: None,
                        ocr: None,
                    },
                    &cancel,
                )
                .is_err(),
                "expected error for {bad}"
            );
        }

        // max_bytes checks
        assert!(
            c.read_image_inner(
                ReadImageArgs {
                    path: "base.jpg".into(),
                    max_bytes: Some(0),
                    ocr: None,
                },
                &cancel,
            )
            .is_err()
        );
        assert!(
            c.read_image_inner(
                ReadImageArgs {
                    path: "base.jpg".into(),
                    max_bytes: Some(8 * 1024 * 1024 + 1),
                    ocr: None,
                },
                &cancel,
            )
            .is_err()
        );
        assert!(
            c.read_image_inner(
                ReadImageArgs {
                    path: "big.png".into(),
                    max_bytes: Some(1024),
                    ocr: None,
                },
                &cancel,
            )
            .is_err()
        );

        // Security isolation: shell_exec cwd, safe_patch, workspace_snapshot, get_info
        assert!(
            crate::shell::resolve_cwd_with_sandbox(
                &crate::sandbox::SandboxPath::new(&root)
                    .unwrap()
                    .with_read_roots(vec![ReadRootSpec {
                        alias: Some("shots".into()),
                        path: shots.clone(),
                    }])
                    .unwrap(),
                Some("@shots"),
            )
            .is_err()
        );
        let patch_out = c
            .safe_patch(
                SafePatchArgs {
                    edits: vec![crate::tools::PatchEdit {
                        path: "@shots/new.txt".into(),
                        old_str: String::new(),
                        new_str: "bad".into(),
                        expect: None,
                        expected_sha256: None,
                        create: true,
                    }],
                    verify: None,
                },
                cancel.clone(),
            )
            .await;
        assert!(patch_out.starts_with("[ERROR]"), "{patch_out}");

        let snap = c.workspace_snapshot(WorkspaceSnapshotArgs::default()).await;
        assert!(snap.contains("@shots"), "{snap}");
        assert!(
            !snap.contains(&shots.to_string_lossy().to_string()),
            "workspace_snapshot leaked raw host path: {snap}"
        );
        let info = mcp.get_info();
        let instr = info.instructions.as_deref().unwrap();
        assert!(instr.contains("@shots"), "{instr}");
        assert!(
            !instr.contains(&shots.to_string_lossy().to_string()),
            "SERVER_INSTRUCTIONS leaked raw host path: {instr}"
        );
    }

    #[test]
    fn worker_tools_advertise_task_id_but_batch_orchestration_does_not() {
        let defs = crate::tools::tool_definitions_with_options(crate::tools::ToolOptions {
            allow_shell_exec: true,
            enable_delegate: true,
            allow_read_image: true,
            readonly_hints_all: false,
        });
        assert!(!defs.is_empty());
        for tool in &defs {
            let props = tool
                .input_schema
                .get("properties")
                .and_then(|v| v.as_object())
                .unwrap_or_else(|| panic!("tool {} missing properties object", tool.name));
            if matches!(
                tool.name.as_ref(),
                "batch_submit" | "batch_status" | "batch_wait" | "batch_cancel"
            ) {
                assert!(
                    !props.contains_key("task_id"),
                    "host batch tool {} must not inherit the worker task_id",
                    tool.name
                );
            } else {
                assert!(
                    props.contains_key("task_id"),
                    "worker tool {} missing task_id in inputSchema.properties",
                    tool.name
                );
            }
        }
    }

    #[tokio::test]
    async fn swarm_routing_isolates_concurrent_worktrees_and_fails_closed() {
        let dir = tempdir().unwrap();
        let default_root = dir.path().join("default");
        let wt_a = dir.path().join("wt_a");
        let wt_b = dir.path().join("wt_b");
        fs::create_dir_all(&default_root).unwrap();
        fs::create_dir_all(&wt_a).unwrap();
        fs::create_dir_all(&wt_b).unwrap();
        fs::write(wt_a.join("file.txt"), "alpha-only\n").unwrap();
        fs::write(wt_b.join("file.txt"), "beta-only\n").unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();

        let bus = std::sync::Arc::new(TaskBus::load(&default_root).unwrap());
        let default_tools = AgentTools::new(&default_root, &allowlist)
            .unwrap()
            .with_task_bus(bus.clone());
        let req_a: SubmitTaskRequest = serde_json::from_value(serde_json::json!({
            "prompt": "task A",
            "allow_concurrent": true,
            "require_task_id": true
        }))
        .unwrap();
        let req_b: SubmitTaskRequest = serde_json::from_value(serde_json::json!({
            "prompt": "task B",
            "allow_concurrent": true,
            "require_task_id": true
        }))
        .unwrap();
        let rec_a = bus.submit_task(req_a).unwrap();
        let rec_b = bus.submit_task(req_b).unwrap();

        let tools_a = AgentTools::new(&wt_a, &allowlist)
            .unwrap()
            .with_task_bus(bus.clone())
            .with_bound_task(rec_a.task_id.clone())
            .with_write_confinement(true);
        let tools_b = AgentTools::new(&wt_b, &allowlist)
            .unwrap()
            .with_task_bus(bus.clone())
            .with_bound_task(rec_b.task_id.clone())
            .with_write_confinement(true);

        let registry: crate::tools::TaskToolsRegistry =
            std::sync::Arc::new(std::sync::RwLock::new(std::collections::HashMap::from([
                (rec_a.task_id.clone(), std::sync::Arc::new(tools_a)),
                (rec_b.task_id.clone(), std::sync::Arc::new(tools_b)),
            ])));
        let server = McpServer::from_shared_with_registry(
            std::sync::Arc::new(std::sync::RwLock::new(std::sync::Arc::new(default_tools))),
            registry.clone(),
            ExecutionGuard::new(),
            crate::tools::ToolOptions {
                allow_shell_exec: false,
                enable_delegate: true,
                allow_read_image: false,
                readonly_hints_all: false,
            },
        );
        let cancel = CancellationToken::new();

        let call_read = |tid: Option<&str>| {
            let mut args = serde_json::Map::new();
            args.insert(
                "items".into(),
                serde_json::json!([{"path": "file.txt", "start_line": 1, "end_line": 5}]),
            );
            if let Some(id) = tid {
                args.insert("task_id".into(), serde_json::Value::String(id.into()));
            }
            CallToolRequestParams::new("batch_read").with_arguments(args)
        };

        let resp_a = server
            .guarded_call(call_read(Some(&rec_a.task_id)), cancel.clone())
            .await
            .unwrap();
        let wire_a = serde_json::to_value(ServerResult::from(resp_a)).unwrap();
        let text_a = wire_a["content"][0]["text"].as_str().unwrap();
        assert_ne!(wire_a["isError"], true, "{text_a}");
        assert!(text_a.contains("alpha-only") && !text_a.contains("beta-only"));

        let resp_b = server
            .guarded_call(call_read(Some(&rec_b.task_id)), cancel.clone())
            .await
            .unwrap();
        let wire_b = serde_json::to_value(ServerResult::from(resp_b)).unwrap();
        let text_b = wire_b["content"][0]["text"].as_str().unwrap();
        assert_ne!(wire_b["isError"], true, "{text_b}");
        assert!(text_b.contains("beta-only") && !text_b.contains("alpha-only"));

        let mut patch_args = serde_json::Map::new();
        patch_args.insert("task_id".into(), serde_json::json!(rec_a.task_id));
        patch_args.insert(
            "edits".into(),
            serde_json::json!([{
                "path": "file.txt",
                "old_str": "alpha-only",
                "new_str": "alpha-patched"
            }]),
        );
        let patch_resp = server
            .guarded_call(
                CallToolRequestParams::new("safe_patch").with_arguments(patch_args),
                cancel.clone(),
            )
            .await
            .unwrap();
        let patch_wire = serde_json::to_value(ServerResult::from(patch_resp)).unwrap();
        assert_ne!(patch_wire["isError"], true, "{patch_wire}");
        assert_eq!(
            fs::read_to_string(wt_a.join("file.txt")).unwrap(),
            "alpha-patched\n"
        );
        assert_eq!(
            fs::read_to_string(wt_b.join("file.txt")).unwrap(),
            "beta-only\n"
        );

        let missing = server
            .guarded_call(call_read(None), cancel.clone())
            .await
            .unwrap();
        let missing_wire = serde_json::to_value(ServerResult::from(missing)).unwrap();
        assert_eq!(missing_wire["isError"], true);
        assert!(
            missing_wire["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("task_id is required")
        );

        let unknown = server
            .guarded_call(call_read(Some("t_unknown")), cancel.clone())
            .await
            .unwrap();
        let unknown_wire = serde_json::to_value(ServerResult::from(unknown)).unwrap();
        assert_eq!(unknown_wire["isError"], true);
        assert!(
            unknown_wire["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unknown task_id")
        );

        bus.cancel_task(&rec_b.task_id).unwrap();
        registry.write().unwrap().remove(&rec_b.task_id);
        let terminal = server
            .guarded_call(call_read(Some(&rec_b.task_id)), cancel)
            .await
            .unwrap();
        let terminal_wire = serde_json::to_value(ServerResult::from(terminal)).unwrap();
        assert_eq!(terminal_wire["isError"], true);
        assert!(
            terminal_wire["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("already finalized")
        );
    }

    #[tokio::test]
    async fn isolated_unrestricted_agent_tools_rejects_external_write() {
        let dir = tempdir().unwrap();
        let wt = dir.path().join("wt");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&wt).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let external_existing = outside.join("secret.txt");
        let external_new = outside.join("new.txt");
        fs::write(&external_existing, "untouched").unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();

        let tools = AgentTools::new_with_options(&wt, &allowlist, true, vec![allowlist.clone()])
            .unwrap()
            .with_isolation("iso-branch".into(), None);
        assert!(tools.is_unrestricted());
        assert!(tools.confines_writes_to_root());

        let cancel = CancellationToken::new();
        let edit_out = tools
            .safe_patch(
                crate::tools::SafePatchArgs {
                    edits: vec![crate::tools::PatchEdit {
                        path: external_existing.to_string_lossy().into_owned(),
                        old_str: "untouched".into(),
                        new_str: "pwned".into(),
                        expect: None,
                        expected_sha256: None,
                        create: false,
                    }],
                    verify: None,
                },
                cancel.clone(),
            )
            .await;
        assert!(
            edit_out.contains("isolated workspace confines writes to the task worktree root"),
            "{edit_out}"
        );
        assert_eq!(fs::read_to_string(&external_existing).unwrap(), "untouched");

        let create_out = tools
            .safe_patch(
                crate::tools::SafePatchArgs {
                    edits: vec![crate::tools::PatchEdit {
                        path: external_new.to_string_lossy().into_owned(),
                        old_str: String::new(),
                        new_str: "pwned".into(),
                        expect: None,
                        expected_sha256: None,
                        create: true,
                    }],
                    verify: None,
                },
                cancel,
            )
            .await;
        assert!(
            create_out.contains("isolated workspace confines writes to the task worktree root"),
            "{create_out}"
        );
        assert!(!external_new.exists());
    }

    #[tokio::test]
    async fn worker_tool_schemas_are_normalized_and_omit_duplicate_wire_structured_content() {
        fn assert_flat_gemini_schema(node: &serde_json::Value, path: &str) {
            let Some(obj) = node.as_object() else {
                assert!(
                    !node.is_boolean() || path.ends_with(".additionalProperties"),
                    "unexpected boolean schema at {path}: {node}"
                );
                return;
            };
            for forbidden in [
                "$schema",
                "$defs",
                "definitions",
                "$ref",
                "anyOf",
                "oneOf",
                "title",
            ] {
                assert!(
                    !obj.contains_key(forbidden),
                    "schema at {path} still contains forbidden key {forbidden}: {node}"
                );
            }
            if let Some(ty) = obj.get("type") {
                assert!(
                    ty.is_string(),
                    "schema at {path} must use scalar type, got {ty}"
                );
            }
            if let Some(fmt) = obj.get("format").and_then(serde_json::Value::as_str) {
                assert!(
                    !fmt.starts_with("uint") && !matches!(fmt, "int" | "int8" | "int16"),
                    "schema at {path} still exposes Rust integer format {fmt}"
                );
            }
            if let Some(props) = obj.get("properties").and_then(serde_json::Value::as_object) {
                for (name, child) in props {
                    assert_flat_gemini_schema(child, &format!("{path}.properties.{name}"));
                }
            }
            if let Some(items) = obj.get("items") {
                assert_flat_gemini_schema(items, &format!("{path}.items"));
            }
            if let Some(add) = obj.get("additionalProperties")
                && add.is_object()
            {
                assert_flat_gemini_schema(add, &format!("{path}.additionalProperties"));
            }
        }

        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let bus = std::sync::Arc::new(TaskBus::load(&root).unwrap());
        let core = AgentTools::new(&root, allowlist)
            .unwrap()
            .with_task_bus(bus.clone());
        let server = McpServer::new(core, ExecutionGuard::new());

        let worker_tools = server.tools_for_origin(false);
        assert!(!worker_tools.is_empty());
        for tool in &worker_tools {
            assert!(
                tool.output_schema.is_none(),
                "Worker tool {} must omit outputSchema on Gemini Web wire",
                tool.name
            );
            let schema_val = serde_json::Value::Object((*tool.input_schema).clone());
            assert_flat_gemini_schema(&schema_val, tool.name.as_ref());
        }

        // Local host still retains outputSchema for orchestration/code_context.
        let host_tools = server.tools_for_origin(true);
        let cc = host_tools
            .iter()
            .find(|t| t.name == "code_context")
            .expect("code_context present");
        assert!(cc.output_schema.is_some());
        let host_schema = serde_json::Value::Object((*cc.input_schema).clone());
        assert_flat_gemini_schema(&host_schema, "code_context");

        // Inlined $defs preserve nested object properties and field-level descriptions.
        let all_defs = crate::tools::tool_definitions_with_options(crate::tools::ToolOptions {
            allow_shell_exec: true,
            enable_delegate: true,
            allow_read_image: true,
            readonly_hints_all: false,
        });
        for tool in &all_defs {
            let schema_val = serde_json::Value::Object((*tool.input_schema).clone());
            assert_flat_gemini_schema(&schema_val, tool.name.as_ref());
        }
        let shell_tool = all_defs.iter().find(|t| t.name == "shell_exec").unwrap();
        let shell_prop = &shell_tool.input_schema["properties"]["shell"];
        assert_eq!(shell_prop["type"], "string", "{shell_prop}");
        assert!(shell_prop["enum"].is_array(), "{shell_prop}");
        assert!(
            shell_prop["description"]
                .as_str()
                .is_some_and(|d| d.contains("default")),
            "field-level doc comment must survive $ref inlining: {shell_prop}"
        );

        // Runtime serde backward compatibility: explicit null for optional fields still deserializes,
        // and Worker wire responses omit duplicate structuredContent while LocalHost retains it.
        let submitted = bus
            .submit_task(
                serde_json::from_value::<SubmitTaskRequest>(serde_json::json!({
                    "prompt": "Verify worker wire payload slimming"
                }))
                .unwrap(),
            )
            .unwrap();

        let mut claim_args = serde_json::Map::new();
        claim_args.insert("task_id".into(), serde_json::Value::Null);
        let worker_claim = server
            .guarded_call_with_origin(
                CallToolRequestParams::new("get_pending_task").with_arguments(claim_args),
                CancellationToken::new(),
                false,
            )
            .await
            .unwrap();
        let worker_wire = serde_json::to_value(ServerResult::from(worker_claim)).unwrap();
        assert_ne!(worker_wire["isError"], true, "{worker_wire}");
        assert!(
            worker_wire.get("structuredContent").is_none(),
            "Worker get_pending_task must omit duplicate structuredContent: {worker_wire}"
        );
        let claimed_json: serde_json::Value =
            serde_json::from_str(worker_wire["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(claimed_json["task_id"], submitted.task_id);

        let mut host_claim_args = serde_json::Map::new();
        host_claim_args.insert(
            "task_id".into(),
            serde_json::Value::String(submitted.task_id.clone()),
        );
        let host_claim = server
            .guarded_call_with_origin(
                CallToolRequestParams::new("get_pending_task").with_arguments(host_claim_args),
                CancellationToken::new(),
                true,
            )
            .await
            .unwrap();
        let host_wire = serde_json::to_value(ServerResult::from(host_claim)).unwrap();
        assert_eq!(host_wire["structuredContent"]["task_id"], submitted.task_id);
    }
}
