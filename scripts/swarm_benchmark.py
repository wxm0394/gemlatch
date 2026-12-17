#!/usr/bin/env python3
"""Run a reproducible 1/2/4-way GemLatch swarm benchmark.

Mock CDP runs may start an isolated temporary loopback gateway. Real Gemini Web
runs must attach to an already running gateway with working tunnel/session via
--gateway-port and provide --mention. Provider labels are mandatory and are
never inferred: mock CDP validates the measurement pipeline only and must not
be presented as evidence of real Gemini Web concurrency or speedup.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request


def free_port() -> int:
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return int(listener.getsockname()[1])


def percentile_nearest_rank(values: list[float], percentile: float) -> float:
    ordered = sorted(values)
    rank = max(1, math.ceil(percentile / 100.0 * len(ordered)))
    return ordered[min(rank, len(ordered)) - 1]


def git(workspace: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(workspace), *args],
        check=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    return result.stdout.strip()


def source_revision(repository_root: Path) -> dict:
    commit = subprocess.run(
        ["git", "-C", str(repository_root), "rev-parse", "HEAD"],
        check=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    ).stdout.strip()
    status = subprocess.run(
        ["git", "-C", str(repository_root), "status", "--porcelain"],
        check=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    ).stdout
    return {"commit": commit, "dirty": bool(status.strip())}


def prepare_workspace(workspace: Path) -> str:
    benchmark = workspace / "benchmark"
    benchmark.mkdir(parents=True)
    (benchmark / "context.txt").write_text(
        "Fixed read-only context for the four benchmark tasks.\n", encoding="utf-8"
    )
    for number in range(1, 5):
        (benchmark / f"result_{number}.txt").write_text("TODO\n", encoding="utf-8")
    git(workspace, "init", "-q")
    git(workspace, "config", "user.name", "GemLatch Benchmark")
    git(workspace, "config", "user.email", "benchmark@example.invalid")
    git(workspace, "config", "core.autocrlf", "false")
    git(workspace, "config", "commit.gpgsign", "false")
    git(workspace, "add", ".")
    git(workspace, "commit", "-qm", "fixed benchmark fixture")
    return git(workspace, "rev-parse", "HEAD")


def build_manifest(base_commit: str, mention: str | None = None) -> dict:
    tasks = []
    for number in range(1, 5):
        tasks.append(
            {
                "id": f"benchmark_{number}",
                "prompt": (
                    f"BENCHMARK TASK_{number}: replace TODO in "
                    f"benchmark/result_{number}.txt with TASK_{number}_OK, run "
                    "acceptance, then report completion."
                ),
                "access": "write",
                "template": "build",
                "acceptance": [
                    f'git grep -q "TASK_{number}_OK" -- benchmark/result_{number}.txt'
                ],
            }
        )
    defaults: dict = {
        "isolate": True,
        "context_files": ["benchmark/context.txt"],
        "acceptance_timeout_sec": 60,
        "max_acceptance_retries": 1,
    }
    if mention:
        defaults["mention"] = mention
    return {
        "base_ref": base_commit,
        "defaults": defaults,
        "tasks": tasks,
    }


def local_json(
    port: int,
    path: str,
    payload: dict | None = None,
    timeout: float = 15.0,
) -> dict:
    method = "GET" if payload is None else "POST"
    data = None
    headers = {}
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        headers["Content-Type"] = "application/json"
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}{path}",
        data=data,
        headers=headers,
        method=method,
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            body = response.read()
    except urllib.error.HTTPError as error:
        detail = error.read().decode("utf-8", "replace")
        raise RuntimeError(
            f"gateway {method} {path} failed with HTTP {error.code}: {detail[:1000]}"
        ) from error
    except OSError as error:
        raise RuntimeError(f"gateway {method} {path} failed: {error}") from error
    try:
        value = json.loads(body.decode("utf-8", "replace"))
    except json.JSONDecodeError as error:
        raise RuntimeError(
            f"gateway {method} {path} returned invalid JSON: {body[:1000]!r}"
        ) from error
    if not isinstance(value, dict):
        raise RuntimeError(f"gateway {method} {path} returned non-object JSON")
    return value


def wait_for_gateway(port: int, process: subprocess.Popen | None) -> None:
    deadline = time.monotonic() + 15
    url = f"http://127.0.0.1:{port}/health"
    while time.monotonic() < deadline:
        if process is not None and process.poll() is not None:
            raise RuntimeError(
                f"gateway exited during startup with code {process.returncode}"
            )
        try:
            with urllib.request.urlopen(url, timeout=0.5) as response:
                if response.status == 200:
                    return
        except OSError:
            pass
        time.sleep(0.05)
    raise RuntimeError("gateway did not become healthy within 15 seconds")


def validate_report(report: object, result: subprocess.CompletedProcess[str]) -> dict:
    if not isinstance(report, dict):
        raise RuntimeError(
            f"delegate-batch returned non-object JSON (exit {result.returncode}): "
            f"{result.stdout[:1000]!r}; stderr={result.stderr[:1000]!r}"
        )
    missing = [
        key
        for key in ("duration_ms", "total", "succeeded", "items")
        if key not in report
    ]
    if missing:
        detail = (
            report.get("detail")
            or report.get("error")
            or report.get("reason")
            or report.get("message")
            or "structured error without benchmark fields"
        )
        raise RuntimeError(
            "delegate-batch did not produce a benchmark report "
            f"(process exit {result.returncode}, exit_code={report.get('exit_code')!r}, "
            f"missing={missing}, detail={detail!r}): "
            f"stdout={result.stdout[:1000]!r}; stderr={result.stderr[:1000]!r}"
        )
    for key in ("duration_ms", "total", "succeeded"):
        value = report.get(key)
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise RuntimeError(
                f"delegate-batch report field '{key}' must be numeric, got {value!r}"
            )
    if not isinstance(report.get("items"), list):
        raise RuntimeError("delegate-batch report field 'items' must be a list")
    metrics = report.get("metrics", {})
    if not isinstance(metrics, dict):
        raise RuntimeError("delegate-batch report field 'metrics' must be an object")
    return report


def run_once(
    executable: Path,
    gateway_port: int,
    cdp_port: int,
    workspace: Path,
    manifest_path: Path,
    max_parallel: int,
    selectors: Path | None,
    mention: str | None,
    timeout_sec: int,
) -> dict:
    command = [
        str(executable),
        "delegate-batch",
        "--batch-file",
        str(manifest_path),
        "--port",
        str(gateway_port),
        "--cdp-port",
        str(cdp_port),
        "--max-parallel",
        str(max_parallel),
        "--max-stdout-bytes",
        "262144",
        "--format",
        "json",
    ]
    if selectors is not None:
        command += ["--selectors", str(selectors)]
    if mention:
        command += ["--mention", mention]
    environment = os.environ.copy()
    environment["GEMLATCH_NO_NOTIFY"] = "1"
    result = subprocess.run(
        command,
        cwd=workspace,
        env=environment,
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout_sec,
    )
    try:
        report = json.loads(result.stdout)
    except json.JSONDecodeError as error:
        raise RuntimeError(
            f"delegate-batch returned non-JSON stdout (exit {result.returncode}): "
            f"{result.stdout[:1000]!r}; stderr={result.stderr[:1000]!r}"
        ) from error
    report = validate_report(report, result)
    report["_process_exit_code"] = result.returncode
    return report


def successful_item(item: dict) -> bool:
    return item.get("exit_code") == 0 and item.get("status") != "skipped"


def successful_mcp_calls(report: dict) -> int:
    calls = 0
    for item in report.get("items", []):
        if not isinstance(item, dict) or not successful_item(item):
            continue
        metrics = item.get("metrics", {})
        if isinstance(metrics, dict):
            calls += int(metrics.get("mcp_tool_calls", 0) or 0)
    return calls


def manual_intervention_hits(report: dict) -> int:
    hits = 0
    for item in report.get("items", []):
        if not isinstance(item, dict):
            continue
        if (
            item.get("exit_code") in (3, 4)
            or item.get("send_phase") == "send_state_unknown"
            or item.get("status") == "paused"
        ):
            hits += 1
    if hits == 0 and (
        report.get("status") == "paused" or bool(report.get("paused_reason"))
    ):
        hits = 1
    return hits


def gate_mismatch_count(report: dict) -> int:
    return sum(
        1
        for item in report.get("items", [])
        if isinstance(item, dict) and item.get("exit_code") == 13
    )


def aggregate_runs(reports: list[dict], parallel: int) -> dict:
    wall = [float(report["duration_ms"]) for report in reports]
    total_tasks = sum(int(report["total"]) for report in reports)
    succeeded = sum(int(report["succeeded"]) for report in reports)
    calls = sum(successful_mcp_calls(report) for report in reports)
    interventions = sum(manual_intervention_hits(report) for report in reports)
    mismatches = sum(gate_mismatch_count(report) for report in reports)
    stage_samples = []
    for report in reports:
        metrics = report.get("metrics", {})
        stage_samples.append(metrics if isinstance(metrics, dict) else {})
    return {
        "max_parallel": parallel,
        "runs": len(reports),
        "wall_duration_ms": {
            "median": percentile_nearest_rank(wall, 50),
            "p95": percentile_nearest_rank(wall, 95),
        },
        "success_rate": succeeded / total_tasks if total_tasks else 0.0,
        "manual_interventions": interventions,
        "gate_mismatches": mismatches,
        "mcp_tool_calls_per_success": calls / succeeded if succeeded else None,
        "stage_samples": stage_samples,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gemlatch", type=Path, required=True, help="Built gemlatch executable")
    parser.add_argument("--provider", choices=("real-gemini", "mock-cdp"), required=True)
    parser.add_argument(
        "--gateway-port",
        "--port",
        dest="gateway_port",
        type=int,
        help="Attach to an already running gateway on this loopback port and switch/restore its workspace",
    )
    parser.add_argument(
        "--mention",
        help="Custom MCP App name to @-mention in new Gemini Web chats (required for real-gemini)",
    )
    parser.add_argument("--cdp-port", type=int, default=9222)
    parser.add_argument("--parallel", type=int, nargs="+", default=[1, 2, 4])
    parser.add_argument("--repetitions", type=int, default=3)
    parser.add_argument("--run-timeout-sec", type=int, default=1800)
    parser.add_argument("--selectors", type=Path)
    parser.add_argument("--output-dir", type=Path, default=Path("benchmark-results"))
    args = parser.parse_args()
    if args.repetitions < 1:
        parser.error("--repetitions must be at least 1")
    if any(level not in range(1, 9) for level in args.parallel):
        parser.error("--parallel values must be between 1 and 8")
    mention = args.mention.strip() if args.mention else None
    if args.provider == "real-gemini":
        if args.gateway_port is None:
            parser.error(
                "--provider real-gemini requires --gateway-port so the benchmark attaches "
                "to an already running, tunnel/session-configured gateway"
            )
        if not mention:
            parser.error(
                "--provider real-gemini requires --mention <AppName> so new chats activate the MCP App"
            )
    if args.gateway_port is not None and not (1 <= args.gateway_port <= 65535):
        parser.error("--gateway-port must be between 1 and 65535")

    executable = args.gemlatch.resolve()
    if not executable.is_file():
        parser.error(f"gemlatch executable not found: {executable}")
    output_dir = args.output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    selectors = args.selectors.resolve() if args.selectors is not None else None
    repository_root = Path(__file__).resolve().parent.parent
    allowlist = repository_root / "allowlist.toml"
    if args.gateway_port is None and not allowlist.is_file():
        raise RuntimeError(f"shipped allowlist not found: {allowlist}")

    attached = args.gateway_port is not None
    gateway_port = args.gateway_port
    original_workspace: str | None = None
    gateway_process: subprocess.Popen | None = None
    gateway_stderr = None
    primary_error: BaseException | None = None

    with tempfile.TemporaryDirectory(prefix="gemlatch-swarm-benchmark-") as temporary:
        temporary_root = Path(temporary)
        workspace = temporary_root / "workspace"
        workspace.mkdir()
        base_commit = prepare_workspace(workspace)
        manifest_path = temporary_root / "manifest.json"
        manifest_path.write_text(
            json.dumps(build_manifest(base_commit, mention), indent=2),
            encoding="utf-8",
        )
        try:
            if attached:
                assert gateway_port is not None
                wait_for_gateway(gateway_port, None)
                health = local_json(gateway_port, "/health")
                if health.get("delegate") is not True:
                    raise RuntimeError(
                        f"gateway on port {gateway_port} has delegate mode disabled; "
                        "restart it with --enable-delegate before running the benchmark"
                    )
                workspace_info = local_json(gateway_port, "/local/workspace")
                original_workspace = workspace_info.get("root")
                if not isinstance(original_workspace, str) or not original_workspace:
                    raise RuntimeError("gateway /local/workspace omitted the current root")
                local_json(
                    gateway_port,
                    "/local/workspace",
                    {"root": str(workspace)},
                )
            else:
                gateway_port = free_port()
                key_file = temporary_root / "secret.key"
                gateway_stderr = (temporary_root / "gateway.stderr.log").open(
                    "w+", encoding="utf-8"
                )
                gateway_process = subprocess.Popen(
                    [
                        str(executable),
                        "--root",
                        str(workspace),
                        "--host",
                        "127.0.0.1",
                        "--port",
                        str(gateway_port),
                        "--allowlist",
                        str(allowlist),
                        "--key-file",
                        str(key_file),
                        "--enable-delegate",
                    ],
                    cwd=repository_root,
                    stdout=subprocess.DEVNULL,
                    stderr=gateway_stderr,
                )
                wait_for_gateway(gateway_port, gateway_process)

            aggregated = []
            for level in args.parallel:
                reports = []
                for repetition in range(1, args.repetitions + 1):
                    report = run_once(
                        executable,
                        gateway_port,
                        args.cdp_port,
                        workspace,
                        manifest_path,
                        level,
                        selectors,
                        mention,
                        args.run_timeout_sec,
                    )
                    reports.append(report)
                    path = (
                        output_dir
                        / f"provider-{args.provider}-parallel-{level}-run-{repetition}.json"
                    )
                    path.write_text(
                        json.dumps(report, indent=2) + "\n", encoding="utf-8"
                    )
                aggregated.append(aggregate_runs(reports, level))
        except BaseException as error:
            primary_error = error
            raise
        finally:
            restore_error: BaseException | None = None
            if attached and original_workspace is not None and gateway_port is not None:
                try:
                    local_json(
                        gateway_port,
                        "/local/workspace",
                        {"root": original_workspace},
                    )
                except BaseException as error:
                    restore_error = error
                    print(
                        "swarm benchmark: failed to restore gateway workspace "
                        f"{original_workspace!r}: {error}",
                        file=sys.stderr,
                    )
            if gateway_process is not None:
                gateway_process.terminate()
                try:
                    gateway_process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    gateway_process.kill()
                    gateway_process.wait()
            if gateway_stderr is not None:
                gateway_stderr.close()
            if restore_error is not None and primary_error is None:
                raise RuntimeError(
                    f"failed to restore gateway workspace {original_workspace!r}: {restore_error}"
                ) from restore_error

    summary = {
        "schema_version": 1,
        "measured_at": dt.datetime.now(dt.timezone.utc).isoformat(),
        "provider": args.provider,
        "source_revision": source_revision(repository_root),
        "configuration": {
            "tasks": 4,
            "base_commit": base_commit,
            "acceptance": "git grep fixed task content",
            "parallel_levels": args.parallel,
            "repetitions": args.repetitions,
            "cdp_port": args.cdp_port,
            "gateway_mode": "attached" if attached else "temporary",
            "gateway_port": gateway_port,
            "mention": mention,
            "dispatch_stagger_ms": os.environ.get(
                "GEMLATCH_SWARM_STAGGER_MS", "2000 (default)"
            ),
        },
        "results": aggregated,
        "note": (
            "Provider is recorded explicitly. Mock CDP validates the measurement "
            "pipeline only; real Gemini Web results require a signed-in, stable "
            "browser attached through an existing tunneled gateway."
        ),
    }
    summary_path = output_dir / f"summary-{args.provider}.json"
    summary_path.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (RuntimeError, subprocess.TimeoutExpired) as error:
        print(f"swarm benchmark: {error}", file=sys.stderr)
        sys.exit(2)
