"""Verify platform receipts against immutable archive bytes and release SHA."""
import hashlib
import json
from pathlib import Path
import sys

directory, expected_sha, expected_tag = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
platforms = {"windows-x86_64", "linux-x86_64", "macos-aarch64"}
checksums = []
for receipt_path in directory.glob("*.verified.json"):
    receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    if receipt["platform"] not in platforms:
        raise SystemExit("Unexpected or duplicate archive platform")
    platforms.remove(receipt["platform"])
    if receipt["sha"] != expected_sha or receipt["tag"] != expected_tag or receipt["smoke"] != "passed":
        raise SystemExit(f"Receipt is not bound to this successful release: {receipt_path.name}")
    if receipt.get("source_dirty") is not False:
        raise SystemExit(f"Receipt lacks clean source evidence: {receipt_path.name}")
    archive_name = receipt["archive"]
    if Path(archive_name).name != archive_name:
        raise SystemExit("Unsafe archive path in receipt")
    extension = "zip" if receipt["platform"].startswith("windows") else "tar.gz"
    if archive_name != f"gemlatch-{expected_tag}-{receipt['platform']}.{extension}":
        raise SystemExit("Archive name does not match receipt platform and tag")
    with (directory / archive_name).open("rb") as handle:
        digest = hashlib.file_digest(handle, "sha256").hexdigest()
    if digest != receipt["sha256"]:
        raise SystemExit(f"Archive changed since native verification: {archive_name}")
    checksums.append(f"{digest}  {archive_name}\n")
if platforms:
    raise SystemExit(f"Missing verified platforms: {sorted(platforms)}")
archives = {path.name for path in directory.iterdir() if path.name.endswith((".zip", ".tar.gz"))}
if archives != {line.split("  ", 1)[1].strip() for line in checksums}:
    raise SystemExit("Unverified distribution archive present")
(directory / "SHA256SUMS.txt").write_text("".join(sorted(checksums)), encoding="ascii")
print("All three immutable archives match this SHA and tag")
