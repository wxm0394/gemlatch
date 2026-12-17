"""Fail closed on advisories, unmaintained crates, yanks, and expired exceptions.

Fresh resolution happens in a disposable copy and never changes Cargo.lock.
"""
import argparse
import datetime
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def audit(root):
    result = subprocess.run(["cargo", "audit", "--json"], cwd=root, capture_output=True, text=True, encoding="utf-8", errors="replace")
    try:
        report = json.loads(result.stdout)
    except json.JSONDecodeError:
        raise SystemExit(f"Advisory scanner failed: {result.stderr}")
    policy = json.loads((ROOT / ".github/dependency-exceptions.json").read_text(encoding="utf-8"))
    exceptions = {}
    today = datetime.datetime.now(datetime.timezone.utc).date()
    for item in policy["exceptions"]:
        if not all(item.get(field) for field in ("id", "owner", "reason", "expires", "removal_condition")):
            raise SystemExit("Dependency exception lacks required ownership/expiry metadata")
        if datetime.date.fromisoformat(item["expires"]) <= today:
            raise SystemExit(f"Expired dependency exception: {item['id']}")
        exceptions[item["id"]] = item
    findings = list(report.get("vulnerabilities", {}).get("list", []))
    for warnings in report.get("warnings", {}).values():
        findings.extend(warnings)
    blocked = []
    for finding in findings:
        advisory = finding.get("advisory") or {}
        package = finding.get("package") or {}
        identity = advisory.get("id") or f"yanked:{package.get('name')}@{package.get('version')}"
        if identity not in exceptions:
            blocked.append(identity)
    if blocked:
        raise SystemExit(f"Dependency policy rejected: {', '.join(blocked)}")
    if result.returncode and not findings:
        raise SystemExit(f"Scanner failed without a usable finding: {result.stderr}")
    print(f"Dependency policy passed ({len(findings)} reviewed exceptions)")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--fresh-resolution", action="store_true")
    args = parser.parse_args()
    audit(ROOT)
    if args.fresh_resolution:
        with tempfile.TemporaryDirectory(prefix="gemlatch-resolution-") as temporary:
            target = Path(temporary)
            shutil.copy2(ROOT / "Cargo.toml", target)
            shutil.copy2(ROOT / "allowlist.toml", target)
            for name in ("src", "tests", "examples"):
                shutil.copytree(ROOT / name, target / name)
            subprocess.run(["cargo", "generate-lockfile"], cwd=target, check=True)
            environment = dict(os.environ, CARGO_TARGET_DIR=str(ROOT / "target/fresh-resolution"))
            subprocess.run(["cargo", "check", "--locked", "--workspace", "--all-targets"], cwd=target, env=environment, check=True)
            audit(target)
        print("Fresh dependency resolution/build passed; temporary workspace removed")


if __name__ == "__main__":
    main()
