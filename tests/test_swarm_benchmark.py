import importlib.util
from pathlib import Path
import subprocess
import unittest


SPEC = importlib.util.spec_from_file_location(
    "swarm_benchmark",
    Path(__file__).resolve().parent.parent / "scripts" / "swarm_benchmark.py",
)
benchmark = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(benchmark)


def make_report(
    duration_ms: int,
    items: list[dict],
    *,
    total: int | None = None,
    succeeded: int | None = None,
    status: str = "completed",
    paused_reason: str | None = None,
    metrics: dict | None = None,
) -> dict:
    return {
        "duration_ms": duration_ms,
        "total": len(items) if total is None else total,
        "succeeded": (
            sum(
                1
                for item in items
                if item.get("exit_code") == 0 and item.get("status") != "skipped"
            )
            if succeeded is None
            else succeeded
        ),
        "status": status,
        "paused_reason": paused_reason,
        "metrics": metrics if metrics is not None else {},
        "items": items,
    }


class SwarmBenchmarkAggregationTests(unittest.TestCase):
    def test_manual_interventions_use_exit_codes_3_and_4(self) -> None:
        reports = [
            make_report(100, [{"exit_code": 4, "status": "needs_human"}]),
            make_report(101, [{"exit_code": 3, "status": "needs_input"}]),
            make_report(102, [{"exit_code": 13, "status": "failed"}]),
            make_report(103, [{"exit_code": 0, "send_phase": "send_state_unknown"}]),
            make_report(104, [{"exit_code": 1, "status": "paused"}]),
            make_report(
                105,
                [{"exit_code": None, "status": "queued"}],
                status="paused",
                paused_reason="manual",
            ),
        ]
        aggregate = benchmark.aggregate_runs(reports, 1)
        self.assertEqual(aggregate["manual_interventions"], 5)
        self.assertEqual(aggregate["gate_mismatches"], 1)

    def test_manual_interventions_do_not_double_count_batch_and_item_pause(self) -> None:
        report = make_report(
            100,
            [{"exit_code": 4, "status": "needs_human"}],
            status="paused",
            paused_reason="approval",
        )
        self.assertEqual(benchmark.manual_intervention_hits(report), 1)

    def test_calls_per_success_ignores_failed_and_skipped_items(self) -> None:
        reports = [
            make_report(
                10,
                [
                    {"exit_code": 0, "metrics": {"mcp_tool_calls": 3}},
                    {"exit_code": 4, "metrics": {"mcp_tool_calls": 5}},
                ],
                metrics={"mcp_tool_calls": 8},
            ),
            make_report(
                20,
                [
                    {"exit_code": 0, "metrics": {"mcp_tool_calls": 4}},
                    {
                        "exit_code": 1,
                        "status": "skipped",
                        "metrics": {"mcp_tool_calls": 9},
                    },
                ],
                metrics={"mcp_tool_calls": 13},
            ),
        ]
        aggregate = benchmark.aggregate_runs(reports, 2)
        self.assertEqual(aggregate["mcp_tool_calls_per_success"], 3.5)
        self.assertEqual(len(aggregate["stage_samples"]), 2)
        self.assertNotIn("stage_totals", aggregate)

    def test_median_uses_nearest_rank_and_stage_samples_are_per_run(self) -> None:
        reports = [
            make_report(duration, [], metrics={"wall_total_ms": duration})
            for duration in (10, 20, 30, 40)
        ]
        aggregate = benchmark.aggregate_runs(reports, 1)
        self.assertEqual(aggregate["wall_duration_ms"]["median"], 20)
        self.assertEqual(aggregate["wall_duration_ms"]["p95"], 40)
        self.assertEqual(
            aggregate["stage_samples"],
            [{"wall_total_ms": duration} for duration in (10, 20, 30, 40)],
        )

    def test_structured_error_json_is_reported_clearly(self) -> None:
        result = subprocess.CompletedProcess(
            args=["gemlatch", "delegate-batch"],
            returncode=1,
            stdout='{"ok":false,"exit_code":1,"reason":"local_error","detail":"bad"}',
            stderr="",
        )
        with self.assertRaisesRegex(RuntimeError, "did not produce a benchmark report") as ctx:
            benchmark.validate_report(
                {"ok": False, "exit_code": 1, "reason": "local_error", "detail": "bad"},
                result,
            )
        self.assertIn("local_error", str(ctx.exception))
        self.assertIn("bad", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
