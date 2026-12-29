use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gemlatch::cdp::{CdpClient, CdpError, validate_loopback_ws};
use gemlatch::gemini_dom::{DomError, DomSelectors, attach_files};
use gemlatch::local_http::validate_loopback_host;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

async fn spawn_mock_cdp() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        // Send an unsolicited CDP event before any responses to verify filtering.
        let _ = ws
            .send(Message::Text(
                json!({"method": "Page.loadEventFired", "params": {"timestamp": 1.0}})
                    .to_string()
                    .into(),
            ))
            .await;

        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap_or("");
            match method {
                "Runtime.evaluate" => {
                    // Emit another noise event first.
                    let _ = ws
                        .send(Message::Text(
                            json!({"method": "Runtime.consoleAPICalled", "params": {}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let expr = req["params"]["expression"].as_str().unwrap_or("");
                    let resp = json!({
                        "id": id,
                        "result": { "result": { "type": "object", "value": { "echo": expr } } }
                    });
                    let _ = ws.send(Message::Text(resp.to_string().into())).await;
                }
                "Slow.method" => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                "Disconnect.now" => {
                    let _ = ws.close(None).await;
                    break;
                }
                _ => {
                    let resp = json!({ "id": id, "result": { "ok": true } });
                    let _ = ws.send(Message::Text(resp.to_string().into())).await;
                }
            }
        }
    });
    (format!("ws://127.0.0.1:{port}/devtools/page/mock"), handle)
}

#[tokio::test]
async fn cdp_correlates_ids_ignores_events_and_handles_timeout_and_disconnect() {
    let (ws_url, _server) = spawn_mock_cdp().await;
    let client = CdpClient::connect(&ws_url, Duration::from_secs(3))
        .await
        .unwrap();

    let val = client.eval_json("1 + 1").await.unwrap();
    assert_eq!(val["echo"], "1 + 1");

    // Concurrent calls should correlate cleanly.
    let (r1, r2) = tokio::join!(client.eval_json("first"), client.eval_json("second"));
    assert_eq!(r1.unwrap()["echo"], "first");
    assert_eq!(r2.unwrap()["echo"], "second");

    // Timeout works cleanly.
    let err = client
        .call("Slow.method", json!({}), Duration::from_millis(80))
        .await
        .unwrap_err();
    assert!(matches!(err, CdpError::Timeout { .. }), "{err:?}");

    // Disconnect fails pending call cleanly.
    let err = client
        .call("Disconnect.now", json!({}), Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(matches!(err, CdpError::Closed), "{err:?}");
}

#[test]
fn loopback_guards_reject_remote_hosts() {
    assert!(validate_loopback_host("127.0.0.1").is_ok());
    assert!(validate_loopback_host("localhost").is_ok());
    assert!(validate_loopback_host("example.com").is_err());

    assert!(validate_loopback_ws("ws://127.0.0.1:9222/devtools/page/1").is_ok());
    assert!(validate_loopback_ws("ws://[::1]:9222/devtools/page/1").is_ok());
    assert!(validate_loopback_ws("ws://localhost:9222/devtools/page/1").is_err());
    assert!(validate_loopback_ws("wss://127.0.0.1:9222/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://192.168.1.5:9222/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://127.0.0.1:9222@evil.com/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://127.0.0.1@evil.com/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://user:pass@127.0.0.1:9222/devtools/page/1").is_err());
}

#[test]
fn javascript_probe_recognizes_real_card_labels_and_hashes_the_reply() {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/gemini_probe_fixtures.js"
    );
    match Command::new("node").arg(script).output() {
        Ok(output) => assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            eprintln!("Node.js unavailable. Run the JavaScript probe fixture separately.");
        }
        Err(err) => panic!("could not launch the JavaScript fixture: {err}"),
    }
}

#[derive(Clone, Copy)]
enum AttachMockMode {
    PrimaryMenu,
    FallbackFileInput,
    UploadError,
}

#[derive(Default)]
struct AttachMockTrace {
    intercept_calls: Vec<bool>,
    mouse_clicks: usize,
    backend_node_files: Vec<(i64, Vec<String>)>,
    node_id_files: Vec<(i64, Vec<String>)>,
}

async fn spawn_attach_mock_cdp(
    mode: AttachMockMode,
) -> (
    String,
    Arc<Mutex<AttachMockTrace>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let trace = Arc::new(Mutex::new(AttachMockTrace::default()));
    let trace_srv = trace.clone();
    let handle = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut menu_open = false;
        let mut files_set = false;
        let mut status_probes = 0usize;

        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap_or("");
            let result = match method {
                "Page.setInterceptFileChooserDialog" => {
                    let enabled = req["params"]["enabled"].as_bool().unwrap_or(false);
                    trace_srv.lock().unwrap().intercept_calls.push(enabled);
                    json!({})
                }
                "Input.dispatchMouseEvent" => {
                    if req["params"]["type"].as_str() == Some("mouseReleased") {
                        let clicks = {
                            let mut g = trace_srv.lock().unwrap();
                            g.mouse_clicks += 1;
                            g.mouse_clicks
                        };
                        if matches!(
                            mode,
                            AttachMockMode::PrimaryMenu | AttachMockMode::UploadError
                        ) {
                            if clicks == 1 {
                                menu_open = true;
                            } else if clicks == 2 {
                                let _ = ws
                                    .send(Message::Text(
                                        json!({"method": "Runtime.consoleAPICalled", "params": {}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = ws
                                    .send(Message::Text(
                                        json!({
                                            "method": "Page.fileChooserOpened",
                                            "params": { "frameId": "F1", "mode": "selectMultiple", "backendNodeId": 4242 }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                    json!({})
                }
                "DOM.getDocument" => json!({ "root": { "nodeId": 1 } }),
                "DOM.querySelector" => {
                    if matches!(mode, AttachMockMode::FallbackFileInput) {
                        json!({ "nodeId": 77 })
                    } else {
                        json!({ "nodeId": 0 })
                    }
                }
                "DOM.setFileInputFiles" => {
                    files_set = true;
                    let files: Vec<String> = req["params"]["files"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap().to_owned())
                        .collect();
                    if let Some(bn) = req["params"]["backendNodeId"].as_i64() {
                        trace_srv
                            .lock()
                            .unwrap()
                            .backend_node_files
                            .push((bn, files));
                    } else if let Some(nid) = req["params"]["nodeId"].as_i64() {
                        trace_srv.lock().unwrap().node_id_files.push((nid, files));
                    }
                    json!({})
                }
                "Runtime.evaluate" => {
                    let expr = req["params"]["expression"].as_str().unwrap_or("");
                    let val = if expr.contains("loginRedirect") {
                        json!({
                            "url": "https://gemini.google.com/app",
                            "ready_state": "complete",
                            "logged_in": true,
                            "login_redirect": false,
                            "captcha_or_rate_limit": false,
                            "input_ready": true,
                            "send_enabled": true,
                            "generating": false,
                            "approval_card_visible": false,
                            "reply_count": 0,
                            "last_reply_len": 0,
                            "last_reply_fingerprint": 0,
                            "last_reply_preview": "",
                            "ui_mode": null,
                            "web_model": null
                        })
                    } else if expr.contains("previewSelectors") {
                        if !files_set {
                            json!({ "preview_count": 0, "loading": false, "images_ready": true, "upload_error": "" })
                        } else if matches!(mode, AttachMockMode::UploadError) {
                            json!({ "preview_count": 0, "loading": false, "images_ready": true, "upload_error": "Upload failed: unsupported file" })
                        } else {
                            status_probes += 1;
                            if status_probes == 1 {
                                json!({ "preview_count": 1, "loading": true, "images_ready": false, "upload_error": "" })
                            } else {
                                json!({ "preview_count": 1, "loading": false, "images_ready": true, "upload_error": "" })
                            }
                        }
                    } else if expr.contains("r.width > 10 && r.height > 10") {
                        if matches!(mode, AttachMockMode::FallbackFileInput) {
                            Value::Null
                        } else {
                            json!({ "x": 100.0, "y": 200.0, "w": 36.0, "h": 36.0 })
                        }
                    } else if expr.contains("isLocalUpload") {
                        if menu_open {
                            json!({ "x": 150.0, "y": 250.0, "w": 180.0, "h": 40.0 })
                        } else {
                            Value::Null
                        }
                    } else {
                        json!({})
                    };
                    json!({ "result": { "value": val } })
                }
                _ => json!({}),
            };
            let resp = json!({ "id": id, "result": result }).to_string();
            let _ = ws.send(Message::Text(resp.into())).await;
        }
    });
    (
        format!("ws://127.0.0.1:{port}/devtools/page/attach"),
        trace,
        handle,
    )
}

#[tokio::test]
async fn cdp_events_and_attach_files_cover_primary_fallback_and_error_paths() {
    // 1. Primary path: FileChooser interception + menu click + loading -> ready transition.
    let (ws_url, trace, _srv) = spawn_attach_mock_cdp(AttachMockMode::PrimaryMenu).await;
    let client = CdpClient::connect(&ws_url, Duration::from_secs(3))
        .await
        .unwrap();
    let selectors = DomSelectors::default();
    let files = vec![PathBuf::from("/tmp/sample.png")];
    attach_files(&client, &selectors, &files).await.unwrap();
    {
        let t = trace.lock().unwrap();
        assert_eq!(t.intercept_calls, vec![true, false]);
        assert_eq!(t.mouse_clicks, 2);
        assert_eq!(
            t.backend_node_files,
            vec![(4242, vec!["/tmp/sample.png".to_owned()])]
        );
        assert!(t.node_id_files.is_empty());
    }

    // 2. Fallback path: no upload button -> DOM.querySelector -> DOM.setFileInputFiles(nodeId).
    let (ws_url2, trace2, _srv2) = spawn_attach_mock_cdp(AttachMockMode::FallbackFileInput).await;
    let client2 = CdpClient::connect(&ws_url2, Duration::from_secs(3))
        .await
        .unwrap();
    attach_files(&client2, &selectors, &files).await.unwrap();
    {
        let t = trace2.lock().unwrap();
        assert_eq!(t.intercept_calls, vec![true, false]);
        assert!(t.backend_node_files.is_empty());
        assert_eq!(
            t.node_id_files,
            vec![(77, vec!["/tmp/sample.png".to_owned()])]
        );
    }

    // 3. Upload error path: toast error returns AttachmentFailed.
    let (ws_url3, trace3, _srv3) = spawn_attach_mock_cdp(AttachMockMode::UploadError).await;
    let client3 = CdpClient::connect(&ws_url3, Duration::from_secs(3))
        .await
        .unwrap();
    let err = attach_files(&client3, &selectors, &files)
        .await
        .unwrap_err();
    assert!(
        matches!(err, DomError::AttachmentFailed(ref msg) if msg.contains("unsupported file")),
        "{err:?}"
    );
    assert_eq!(trace3.lock().unwrap().intercept_calls, vec![true, false]);
}

#[tokio::test]
async fn mouse_click_retries_only_transient_mouse_moved_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let events_srv = events.clone();
    let _server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut moved_seen = 0usize;
        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            if req["method"].as_str() == Some("Input.dispatchMouseEvent") {
                let kind = req["params"]["type"].as_str().unwrap_or("").to_owned();
                events_srv.lock().unwrap().push(kind.clone());
                if kind == "mouseMoved" {
                    moved_seen += 1;
                    if moved_seen == 1 {
                        // Drop/delay the first mouseMoved beyond the test timeout to simulate hydration stall.
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                }
            }
            let resp = json!({ "id": id, "result": {} });
            let _ = ws.send(Message::Text(resp.to_string().into())).await;
        }
    });

    let ws_url = format!("ws://127.0.0.1:{port}/devtools/page/click-retry");
    let client = CdpClient::connect(&ws_url, Duration::from_secs(3))
        .await
        .unwrap();
    client
        .mouse_click_with_timeout(12.0, 34.0, Duration::from_millis(80))
        .await
        .unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        vec!["mouseMoved", "mouseMoved", "mousePressed", "mouseReleased"]
    );
}

#[tokio::test]
async fn cdp_pending_budget_releases_after_cancellation() {
    let (url, server) = spawn_mock_cdp().await;
    let client = Arc::new(
        CdpClient::connect(&url, Duration::from_secs(3))
            .await
            .unwrap(),
    );
    let mut calls = Vec::new();
    for _ in 0..gemlatch::budgets::CDP_PENDING {
        let client = client.clone();
        calls.push(tokio::spawn(async move {
            client
                .call("Slow.method", json!({}), Duration::from_secs(10))
                .await
        }));
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(matches!(
        client
            .call("overflow", json!({}), Duration::from_secs(1))
            .await,
        Err(CdpError::ResourceLimit { .. })
    ));
    for call in calls {
        call.abort();
        let _ = call.await;
    }
    let error = client
        .call("Slow.method", json!({}), Duration::from_millis(20))
        .await
        .unwrap_err();
    assert!(matches!(error, CdpError::Timeout { .. }));
    server.abort();
}

#[tokio::test]
async fn standalone_gemlatch_dom_exceptions_append_to_unified_error_log() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let error_log = dir.path().join("orch.errors.jsonl");
    let bad_selectors = dir.path().join("broken-selectors.toml");
    std::fs::write(&bad_selectors, "input = [unterminated").unwrap();

    // 1. Invalid selectors TOML via real CLI (`probe-cdp`).
    let out1 = std::process::Command::new(env!("CARGO_BIN_EXE_gemlatch"))
        .args(["task", "probe-cdp", "--selectors"])
        .arg(&bad_selectors)
        .env("ORCH_ERROR_LOG_PATH", &error_log)
        .output()
        .unwrap();
    assert_eq!(out1.status.code(), Some(1));

    // 2. Real CDP WebSocket DOM exception during page probe (`probe-cdp`).
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_port = ws_listener.local_addr().unwrap().port();
    let ws_srv = tokio::spawn(async move {
        let Ok((stream, _)) = ws_listener.accept().await else {
            return;
        };
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let resp = json!({
                "id": id,
                "result": {
                    "result": { "type": "object", "subtype": "error", "description": "TypeError: broken DOM at C:\\Users\\dom_secret_owner\\ext.js" },
                    "exceptionDetails": { "text": "Uncaught DOM exception at C:\\Users\\dom_secret_owner\\ext.js" }
                }
            });
            let _ = ws.send(Message::Text(resp.to_string().into())).await;
        }
    });

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdp_port = http_listener.local_addr().unwrap().port();
    let http_srv = tokio::spawn(async move {
        if let Ok((mut sock, _)) = http_listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = serde_json::to_string(&json!([{
                "id": "tab-1",
                "type": "page",
                "title": "Gemini",
                "url": "https://gemini.google.com/app",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/devtools/page/tab-1")
            }]))
            .unwrap();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    });

    let cdp_port_str = cdp_port.to_string();
    let error_log_clone = error_log.clone();
    let out2 = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_gemlatch"))
            .args(["task", "probe-cdp", "--cdp-port", &cdp_port_str])
            .env("ORCH_ERROR_LOG_PATH", &error_log_clone)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(out2.status.code(), Some(1));

    http_srv.abort();
    ws_srv.abort();

    let raw = std::fs::read_to_string(&error_log).unwrap();
    assert!(!raw.contains("dom_secret_owner"));
    let entries: Vec<Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["source"], "gemlatch");
    assert_eq!(entries[0]["code"], "selectors_error");
    assert_eq!(entries[1]["source"], "gemlatch");
    assert_eq!(entries[1]["code"], "cdp_error");
    assert!(
        entries[1]["message"]
            .as_str()
            .unwrap()
            .contains("<LOCAL_PATH>")
    );
}
