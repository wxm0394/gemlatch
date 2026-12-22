"""HTTP/MCP regression smoke.

--isolated starts disposable safe/full-mode services and a temporary Rust workspace,
checks cleanup, and never contacts Gemini. Existing-service mode requires --port,
--key-file and --root; dual-mode checks still launch disposable services.
--allowlist supports testing a distribution archive without a source checkout.
"""
import argparse
import datetime
import contextlib
import http.client
import json
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import time


def _free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _repo_allowlist(exe):
    current = Path(exe).resolve().parent
    for _ in range(6):
        candidate = current / "allowlist.toml"
        if (current / "Cargo.toml").is_file() and candidate.is_file():
            return candidate
        current = current.parent
    raise RuntimeError("repository allowlist.toml not found")


def _spawn_server(exe, root, allowlist, port, key_path, enable):
    arguments = [
        str(exe), "--root", str(root), "--host", "127.0.0.1", "--port", str(port),
        "--key-file", str(key_path), "--allowlist", str(allowlist),
    ]
    if enable:
        arguments.append("--enable-shell-exec")
    process = subprocess.Popen(
        arguments, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    )
    try:
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            if process.poll() is not None:
                raise RuntimeError(f"spawned server exited early rc={process.returncode}")
            try:
                connection = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
                try:
                    connection.request("GET", "/health")
                    response = connection.getresponse()
                    body = response.read()
                    if response.status == 200:
                        return process, json.loads(body)
                finally:
                    connection.close()
            except Exception:
                pass
            time.sleep(0.1)
        raise RuntimeError("spawned server did not become healthy")
    except BaseException:
        _stop_server(process)
        raise


def _rpc_port(port, key, method, params=None):
    payload = {"jsonrpc": "2.0", "id": 1, "method": method}
    if params is not None:
        payload["params"] = params
    headers = {"Accept": "application/json, text/event-stream", "Content-Type": "application/json"}
    if method != "initialize":
        headers["MCP-Protocol-Version"] = "2025-11-25"
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=25)
    try:
        connection.request("POST", "/mcp/" + key, body=json.dumps(payload).encode(), headers=headers)
        response = connection.getresponse()
        return json.loads(response.read())
    finally:
        connection.close()


def _verify_dual_mode(exe, log, allowlist):
    with tempfile.TemporaryDirectory(prefix="gemlatch-dualmode-") as directory:
        _verify_modes(exe, log, allowlist, Path(directory))
    assert not Path(directory).exists(), "dual-mode temporary directory leaked"
    log("dual-mode services stopped and temporary directory removed")

def _verify_modes(exe, log, allowlist, base):

    safe_root = base / "safe"
    safe_root.mkdir()
    safe_port = _free_port()
    safe_key = base / "safe.key"
    process, health = _spawn_server(exe, safe_root, allowlist, safe_port, safe_key, False)
    try:
        key = safe_key.read_text(encoding="ascii").strip()
        assert health["tools"] == 9, health
        assert health.get("shell_exec") is False, health
        reply = _rpc_port(safe_port, key, "tools/list")
        names = [tool["name"] for tool in reply["result"]["tools"]]
        assert len(names) == 9 and "shell_exec" not in names, names
        reply = _rpc_port(
            safe_port, key, "tools/call",
            {"name": "shell_exec", "arguments": {"command": "echo should-not-run"}},
        )
        assert "error" in reply, reply
        log(
            "safe-mode spawn (no flag): tools=9 shell_exec=false; "
            f"direct shell_exec rejected code={reply['error'].get('code')}"
        )
    finally:
        process.kill()
        process.wait()

    enabled_root = base / "enabled"
    enabled_root.mkdir()
    enabled_port = _free_port()
    enabled_key = base / "enabled.key"
    process, health = _spawn_server(
        exe, enabled_root, allowlist, enabled_port, enabled_key, True
    )
    try:
        key = enabled_key.read_text(encoding="ascii").strip()
        assert health["tools"] == 10, health
        assert health.get("shell_exec") is True, health
        reply = _rpc_port(enabled_port, key, "tools/list")
        names = [tool["name"] for tool in reply["result"]["tools"]]
        assert len(names) == 10 and "shell_exec" in names, names
        command = "[Console]::WriteLine('ok')" if sys.platform == "win32" else "printf 'ok\\n'"
        reply = _rpc_port(
            enabled_port, key, "tools/call",
            {"name": "shell_exec", "arguments": {"command": command, "timeout_ms": 15000}},
        )
        assert "error" not in reply, reply
        assert not reply["result"].get("isError", False), reply
        text = "".join(item.get("text", "") for item in reply["result"]["content"])
        assert "ok" in text, text
        log("full-mode spawn (--enable-shell-exec): tools=10 shell_exec=true; shell_exec executes")
    finally:
        process.kill()
        process.wait()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=3006)
    parser.add_argument("--key-file", type=Path)
    parser.add_argument("--exe", required=True, type=Path)
    parser.add_argument("--root", type=Path)
    parser.add_argument("--log", required=True, type=Path)
    parser.add_argument("--allowlist", type=Path)
    parser.add_argument("--isolated", action="store_true")
    args = parser.parse_args()
    args.exe = args.exe.resolve()
    args.allowlist = (args.allowlist or _repo_allowlist(args.exe)).resolve()
    with contextlib.ExitStack() as stack:
        if args.isolated:
            directory = stack.enter_context(tempfile.TemporaryDirectory(prefix="gemlatch-smoke-"))
            args.root = Path(directory) / "workspace"
            (args.root / "src").mkdir(parents=True)
            (args.root / "Cargo.toml").write_text('[package]\nname = "smoke"\nversion = "0.0.0"\nedition = "2024"\n', encoding="utf-8")
            (args.root / "src" / "lib.rs").write_text('pub fn smoke() -> bool { true }\n', encoding="utf-8")
            args.key_file = Path(directory) / "secret.key"
            args.port = _free_port()
            process, _ = _spawn_server(args.exe, args.root, args.allowlist, args.port, args.key_file, True)
            stack.callback(_stop_server, process)
        elif args.key_file is None or args.root is None:
            parser.error("existing-service mode requires --key-file and --root")
        result = _run(args)
    if args.isolated:
        assert not Path(directory).exists(), "smoke temporary directory leaked"
        print("isolated service stopped and temporary directory removed", flush=True)
    return result


def _stop_server(process):
    if process.poll() is None:
        process.kill()
    process.wait(timeout=10)


def _run(args):
    key = args.key_file.read_text(encoding="ascii").rstrip("\r\n")
    assert re.fullmatch(r"[A-Za-z0-9_-]{43}", key), "invalid key format"
    endpoint = "/mcp/" + key
    lines = []

    def log(message):
        message = str(message).replace(key, "<redacted>")
        lines.append(message)
        print(message, flush=True)

    def request(method, path, payload=None, headers=None, expected=200):
        body = None if payload is None else json.dumps(payload).encode("utf-8")
        outgoing = {"Accept": "application/json, text/event-stream"}
        if payload is not None:
            outgoing["Content-Type"] = "application/json"
        outgoing.update(headers or {})
        connection = http.client.HTTPConnection("127.0.0.1", args.port, timeout=25)
        try:
            connection.request(method, path, body=body, headers=outgoing)
            response = connection.getresponse()
            content = response.read()
            received_headers = dict((k.lower(), v) for k, v in response.getheaders())
            assert response.status == expected, f"{method} {path}: expected {expected}, got {response.status}: {content[:200]!r}"
            return content, received_headers
        finally:
            connection.close()

    def rpc(method, params=None, version="2025-11-25", extra_headers=None):
        payload = {"jsonrpc": "2.0", "id": 1, "method": method}
        if params is not None:
            payload["params"] = params
        headers = {} if method == "initialize" else {"MCP-Protocol-Version": version}
        headers.update(extra_headers or {})
        content, received = request("POST", endpoint, payload, headers)
        assert received.get("content-type", "").startswith("application/json"), received
        assert "mcp-session-id" not in received, "expected stateless HTTP"
        result = json.loads(content)
        assert "error" not in result, result
        assert result.get("id") == 1, result
        return result["result"]

    try:
        log("B-3 release-binary smoke at " + datetime.datetime.now(datetime.timezone.utc).isoformat())
        log("Private URL and key: REDACTED; all requests go directly to 127.0.0.1")
        body, _ = request("GET", "/health")
        health = json.loads(body)
        assert health["tools"] == 10
        assert health.get("shell_exec") is True, health
        log("GET /health -> 200 " + body.decode())
        for header in ["X-Forwarded-For", "CF-Connecting-IP", "X-Real-IP"]:
            for method, path in [("GET", "/health"), ("POST", "/abort")]:
                request(method, path, headers={header: "1.2.3.4"}, expected=403)
                log(f"{method} {path} with {header} -> 403")
        request("GET", "/health", headers={"X-Forwarded-For": ""}, expected=403)
        log("GET /health with empty X-Forwarded-For -> 403")
        request("GET", "/health", headers={"Host": "tunnel.example"}, expected=403)
        log("GET /health with public Host -> 403")
        for method in ["GET", "POST", "DELETE"]:
            body, headers = request(method, "/mcp/wrong-key", expected=404)
            assert not body and "server" not in headers and "x-powered-by" not in headers
            log(f"{method} /mcp/wrong-key -> 404 (empty body; no server identity)")
        for path in ["/", "/mcp", "/.env", "/mcp/extra/path"]:
            body, headers = request("GET", path, expected=404)
            assert not body and "server" not in headers and "x-powered-by" not in headers
            log(f"GET {path} -> 404 (empty body; no server identity)")
        for version in ["2025-11-25", "2025-03-26"]:
            result = rpc("initialize", {
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": {"name": "local-b3-smoke", "version": "1.0"},
            }, version)
            assert result["protocolVersion"] == version, result
            instructions = result.get("instructions", "")
            assert instructions.startswith("This MCP server provides path-checked tools")
            assert "verify='cargo_check'" in instructions and "rollback_last" in instructions
            log(f"initialize requested={version} -> 200 negotiated={result['protocolVersion']}; instructions present ({len(instructions)} chars)")
        log("initialize.instructions = " + instructions)
        request("POST", endpoint, {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"MCP-Protocol-Version": "2025-11-25"}, expected=202)
        log("notifications/initialized -> 202")
        tools = rpc("tools/list")["tools"]
        names = ["workspace_snapshot", "code_outline", "code_search", "code_context", "batch_read", "git_diff", "safe_patch", "scoped_exec", "shell_exec", "rollback_last"]
        assert [tool["name"] for tool in tools] == names, tools
        assert len(tools) == 10
        log("tools/list -> 200; exactly 10 tools; no session required")
        for index, tool in enumerate(tools):
            annotations = tool["annotations"]
            assert annotations["readOnlyHint"] is (index < 6), tool
            assert annotations["destructiveHint"] is (index >= 6), tool
            assert tool["inputSchema"]["type"] == "object", tool
            log(f"  {tool['name']}: readOnlyHint={annotations['readOnlyHint']}, destructiveHint={annotations['destructiveHint']}")
        old_tools = rpc("tools/list", version="2025-03-26")["tools"]
        assert [t["name"] for t in old_tools] == names
        log("tools/list MCP-Protocol-Version=2025-03-26 -> 200; 10 tools")
        for name, arguments in [
            ("workspace_snapshot", {"depth": 2, "max_entries": 80}),
            ("code_outline", {"subpath": "src", "max_files": 3}),
        ]:
            result = rpc("tools/call", {"name": name, "arguments": arguments})
            assert not result.get("isError"), result
            text = "\n".join(item.get("text", "") for item in result["content"])
            assert text and not text.startswith("[ERROR]"), text
            if name == "workspace_snapshot":
                assert "[WORKSPACE TREE]" in text and "[WORKSPACE LEDGER]" in text, text
            else:
                assert ".rs:" in text and re.search(r"L\d+", text), "outline must contain actual Rust source signatures"
            log(f"tools/call {name} -> 200 isError={result.get('isError')}; {len(text.encode('utf-8'))} UTF-8 bytes; actual workspace output validated")
        nested = "1"
        for _ in range(400):
            text = ("[" * 120 + nested + "]" * 120).replace("\\", "\\u005c").replace('"', "\\u0022")
            nested = '{"$serde_json::private::RawValue":"' + text + '"}'
        connection = http.client.HTTPConnection("127.0.0.1", args.port, timeout=25)
        try:
            connection.request("POST", endpoint, body=nested.encode(), headers={
                "Content-Type": "application/json", "Accept": "application/json, text/event-stream",
                "MCP-Protocol-Version": "2025-11-25",
            })
            response = connection.getresponse()
            response.read()
            assert response.status in (200, 400, 422), response.status
        finally:
            connection.close()
        request("GET", "/health")
        log("RUSTSEC-2026-0650 payload handled by MCP; process remains healthy")
        # Exercise tunnel-style headers only against our loopback server.
        forwarded = rpc("tools/list", extra_headers={"Host": "tunnel.example", "X-Forwarded-For": "1.2.3.4"})
        assert len(forwarded["tools"]) == 9
        log("Authenticated MCP with public Host + forwarding header -> 200 (local simulation, not an actual tunnel)")
        request("POST", endpoint, {}, {"Origin": "https://untrusted.example"}, expected=403)
        log("Authenticated MCP with untrusted Origin -> 403")
        for method in ["GET", "DELETE"]:
            request(method, endpoint, expected=405)
            log(f"{method} /mcp/<redacted> -> 405 (stateless mode)")
        request("POST", endpoint, {}, {"MCP-Protocol-Version": "2099-01-01"}, expected=400)
        log("Unsupported MCP-Protocol-Version -> 400")
        body, _ = request("POST", "/abort")
        assert json.loads(body)["cancelled"] == 0
        log("POST /abort (direct local; no active tools) -> 200 " + body.decode())
        for label, flags in [
            ("empty root", ["--root", ""]),
            ("missing directory", ["--root", str(args.exe.parent / "b3-nonexistent-root")]),
            ("root is a file", ["--root", str(args.exe)]),
            ("non-loopback host", ["--root", str(args.root), "--host", "0.0.0.0"]),
            ("IPv6 host outside CLI allowlist", ["--root", str(args.root), "--host", "::1"]),
        ]:
            process = subprocess.run([str(args.exe), *flags], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=10)
            assert process.returncode == 1, (label, process.returncode, process.stderr)
            log(f"CLI rejects {label} -> exit(1)")
        help_result = subprocess.run([str(args.exe), "--help"], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=10)
        assert help_result.returncode == 0
        for flag in ["--root", "--host", "--port", "--allowlist", "--key-file", "--enable-shell-exec", "--rotate-key"]:
            assert flag in help_result.stdout
        log("CLI --help -> 0; all 7 flags present")
        _verify_dual_mode(args.exe, log, args.allowlist)
        log("PASS: executable + workspace HTTP/MCP checks and isolated shell_exec mode checks; no Gemini/browser/cloud connection claimed")
        return 0
    except Exception as error:
        log("FAIL: " + type(error).__name__ + ": " + str(error))
        return 1
    finally:
        args.log.parent.mkdir(parents=True, exist_ok=True)
        args.log.write_text("\n".join(lines) + "\n", encoding="utf-8")


if __name__ == "__main__":
    sys.exit(main())
