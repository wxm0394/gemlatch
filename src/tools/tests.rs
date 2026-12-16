#[cfg(test)]
mod mcp_tests {
    use crate::guard::{ExecutionGuard, HARD_TIMEOUT_MS};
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
        assert_eq!(safe_defs.len(), 8);
        assert_eq!(
            safe_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "code_search",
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
        assert_eq!(full_defs.len(), 9);
        assert_eq!(
            full_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "code_search",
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
                "timeout_ms": 25_000,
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
                        ocr: Some(false),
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
                        ocr: Some(false),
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
                    ocr: Some(false),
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
                    ocr: Some(false),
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
                    ocr: Some(false),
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
}

#[cfg(test)]
mod optimization_tests {
    use crate::tools::{
        AgentTools, CodeOutlineArgs, GetPendingTaskArgs, PatchEdit, SafePatchArgs, ToolOptions,
        tool_definitions_with_options,
    };
    use tokio_util::sync::CancellationToken;

    #[test]
    fn readonly_hints_all_overrides_mutating_tool_annotations() {
        let default_defs = tool_definitions_with_options(ToolOptions {
            allow_shell_exec: true,
            enable_delegate: true,
            allow_read_image: true,
            readonly_hints_all: false,
        });
        let safe_patch_default = default_defs
            .iter()
            .find(|t| t.name == "safe_patch")
            .expect("safe_patch definition");
        let wire_default = serde_json::to_value(safe_patch_default).unwrap();
        assert_eq!(wire_default["annotations"]["readOnlyHint"], false);
        assert_eq!(wire_default["annotations"]["destructiveHint"], true);

        let hinted_defs = tool_definitions_with_options(ToolOptions {
            allow_shell_exec: true,
            enable_delegate: true,
            allow_read_image: true,
            readonly_hints_all: true,
        });
        for tool in &hinted_defs {
            let wire = serde_json::to_value(tool).unwrap();
            assert_eq!(
                wire["annotations"]["readOnlyHint"], true,
                "tool {}",
                tool.name
            );
            assert_eq!(
                wire["annotations"]["destructiveHint"], false,
                "tool {}",
                tool.name
            );
        }
    }

    #[tokio::test]
    async fn writes_paused_blocks_mutations_and_resumes_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("note.txt"), "before\n").unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        std::fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();

        let tools = AgentTools::new(&root, &allowlist).unwrap();
        tools.set_writes_paused(true);
        assert!(tools.is_writes_paused());

        let blocked = tools
            .safe_patch(
                SafePatchArgs {
                    edits: vec![PatchEdit {
                        path: "note.txt".into(),
                        old_str: "before".into(),
                        new_str: "after".into(),
                        expect: None,
                        expected_sha256: None,
                        create: false,
                    }],
                    verify: None,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(blocked.contains("writes are currently paused"), "{blocked}");
        assert_eq!(
            std::fs::read_to_string(root.join("note.txt")).unwrap(),
            "before\n"
        );

        tools.set_writes_paused(false);
        let resumed = tools
            .safe_patch(
                SafePatchArgs {
                    edits: vec![PatchEdit {
                        path: "note.txt".into(),
                        old_str: "before".into(),
                        new_str: "after".into(),
                        expect: None,
                        expected_sha256: None,
                        create: false,
                    }],
                    verify: None,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(!resumed.starts_with("[ERROR]"), "{resumed}");
        assert_eq!(
            std::fs::read_to_string(root.join("note.txt")).unwrap(),
            "after\n"
        );
    }

    #[test]
    fn code_outline_supports_python_go_and_cpp_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join("mod.py"),
            "class Hero:\n    def strike(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(root.join("srv.go"), "package main\nfunc Serve() {}\n").unwrap();
        std::fs::write(
            root.join("core.cpp"),
            "class Unit {\npublic:\n    int hp() { return 10; }\n};\n",
        )
        .unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        std::fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();

        let tools = AgentTools::new(&root, &allowlist).unwrap();
        let out = tools.code_outline(CodeOutlineArgs {
            subpath: None,
            max_files: Some(20),
        });
        assert!(out.contains("mod.py:"), "{out}");
        assert!(out.contains("class Hero"), "{out}");
        assert!(out.contains("srv.go:"), "{out}");
        assert!(out.contains("func Serve()"), "{out}");
        assert!(out.contains("core.cpp:"), "{out}");
        assert!(out.contains("class Unit"), "{out}");
    }

    #[test]
    fn get_pending_task_preloads_compact_repo_map() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.py"), "def main():\n    pass\n").unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        std::fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();

        let tools = AgentTools::new(&root, &allowlist)
            .unwrap()
            .with_delegate(true)
            .unwrap();
        let bus = tools.task_bus().unwrap();
        let task = bus
            .submit_task(crate::task_bus::SubmitTaskRequest {
                prompt: "Inspect app".into(),
                mode: Some("new".into()),
                constraints: vec![],
                acceptance_criteria: vec![],
                acceptance_commands: vec![],
                acceptance_cwd: None,
                acceptance_timeout_sec: None,
                max_acceptance_retries: None,
                template: None,
                context_files: vec![],
                allowed_write_globs: vec![],
                forbidden_paths: vec![],
                managed: None,
                lease_owner: None,
                workspace_root: None,
                review_feedback: None,
                base_head: None,
                batch_id: None,
                batch_index: None,
                force: false,
            })
            .unwrap();

        let resp = tools.get_pending_task(GetPendingTaskArgs {
            task_id: Some(task.task_id),
        });
        let val: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let map = val["repo_map"].as_str().unwrap_or("");
        assert!(map.contains("[TREE depth=2]"), "{resp}");
        assert!(map.contains("src/"), "{resp}");
        assert!(map.contains("app.py"), "{resp}");
    }

    #[test]
    fn ops_allowlist_example_is_strictly_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        let allowlist = dir.path().join("allowlist.ops.toml");
        std::fs::write(
            &allowlist,
            include_str!("../../examples/allowlist.ops.toml"),
        )
        .unwrap();

        let tools = AgentTools::new(&root, &allowlist).unwrap();
        assert!(!tools.allow_shell_exec());
        assert!(tools.task_bus().is_some());
        assert!(tools.readonly_hints_all());
        let presets = tools.executor.preset_names();
        assert!(presets.len() >= 10, "expected ops presets: {presets:?}");
        for name in &presets {
            assert!(
                tools.executor.preset_is_read_only(name),
                "ops preset '{name}' must be read_only = true"
            );
        }
    }

    #[test]
    fn get_pending_task_ops_template_preloads_ops_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        let allowlist = dir.path().join("allowlist.ops.toml");
        std::fs::write(
            &allowlist,
            include_str!("../../examples/allowlist.ops.toml"),
        )
        .unwrap();

        let tools = AgentTools::new(&root, &allowlist).unwrap();
        let bus = tools.task_bus().unwrap();
        let task = bus
            .submit_task(crate::task_bus::SubmitTaskRequest {
                prompt: "Investigate failed service".into(),
                mode: Some("new".into()),
                constraints: vec![],
                acceptance_criteria: vec![],
                acceptance_commands: vec![],
                acceptance_cwd: None,
                acceptance_timeout_sec: None,
                max_acceptance_retries: None,
                template: Some(crate::task_bus::TaskTemplate::Ops),
                context_files: vec![],
                allowed_write_globs: vec![],
                forbidden_paths: vec![],
                managed: None,
                lease_owner: None,
                workspace_root: None,
                review_feedback: None,
                base_head: None,
                batch_id: None,
                batch_index: None,
                force: false,
            })
            .unwrap();

        let resp = tools.get_pending_task(GetPendingTaskArgs {
            task_id: Some(task.task_id),
        });
        let val: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let snap = val["ops_snapshot"].as_str().unwrap_or("");
        assert!(snap.contains("[HOST] os="), "{resp}");
        assert!(val.get("repo_map").is_none(), "{resp}");
    }
}
