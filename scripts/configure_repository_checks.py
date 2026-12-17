"""Activate repository quality rules only after the new workflow passes on main.

Requires authenticated gh with repository administration permission. Dry-run is
the default; --apply updates only the named GemLatch ruleset, preserving others.
"""
import argparse
import json
import subprocess


def api(path, method="GET", body=None):
    command = ["gh", "api", path, "--method", method]
    if body is not None:
        command += ["--input", "-"]
    result = subprocess.run(command, input=None if body is None else json.dumps(body),
                            capture_output=True, text=True, encoding="utf-8", errors="replace", check=True)
    return json.loads(result.stdout) if result.stdout.strip() else None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", default="DicSeek/gemlatch")
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    prefix = f"repos/{args.repo}"
    head = api(f"{prefix}/branches/main")["commit"]["sha"]
    checks = api(f"{prefix}/commits/{head}/check-runs?per_page=100")["check_runs"]
    # Reusable workflow jobs include the calling job's name in check contexts.
    candidates = [check for check in checks if check["name"] in
                  ("quality / required-quality", "required-quality") and
                  check["conclusion"] == "success" and check["head_sha"] == head and
                  check.get("app", {}).get("slug") == "github-actions"]
    if len(candidates) != 1:
        raise SystemExit("Expected one successful required-quality check from GitHub Actions on current main; deploy workflow first")
    check = candidates[0]
    payload = {
        "name": "GemLatch required quality", "target": "branch", "enforcement": "active",
        "conditions": {"ref_name": {"include": ["refs/heads/main"], "exclude": []}},
        "rules": [{"type": "required_status_checks", "parameters": {
            "required_status_checks": [{"context": check["name"], "integration_id": check["app"]["id"]}],
            "strict_required_status_checks_policy": True,
        }}],
        "bypass_actors": [],
    }
    if not args.apply:
        print(json.dumps(payload, indent=2))
        return
    # Re-read the ref immediately before mutation; stale evidence is rejected.
    if api(f"{prefix}/branches/main")["commit"]["sha"] != head:
        raise SystemExit("main changed while preparing quality rules; retry after checks complete")
    rulesets = api(f"{prefix}/rulesets")
    matches = [rule for rule in rulesets if rule["name"] == payload["name"]]
    if len(matches) > 1:
        raise SystemExit("Duplicate GemLatch rulesets require manual reconciliation")
    endpoint = f"{prefix}/rulesets" + (f"/{matches[0]['id']}" if matches else "")
    updated = api(endpoint, "PUT" if matches else "POST", payload)
    actual = api(f"{prefix}/rulesets/{updated['id']}")
    for field in ("name", "target", "enforcement", "conditions", "rules", "bypass_actors"):
        if actual[field] != payload[field]:
            raise SystemExit(f"Ruleset verification failed for {field}")
    api(f"{prefix}/vulnerability-alerts", "PUT")
    api(f"{prefix}/vulnerability-alerts")
    print(f"Verified required check {check['name']!r} and dependency alerts on {args.repo}")


if __name__ == "__main__":
    main()
