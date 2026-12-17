"""Assemble and smoke-test the exact native archive that will be published."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parents[1]
PLATFORMS = ("windows-x86_64", "linux-x86_64", "macos-aarch64")


def source_state():
    sha = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True, encoding="utf-8", errors="replace"
    ).strip()
    status = subprocess.check_output(
        ["git", "status", "--porcelain", "--untracked-files=all"],
        cwd=ROOT, text=True, encoding="utf-8", errors="replace",
    )
    return sha, bool(status.strip())


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--platform", choices=PLATFORMS, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--output", type=Path, default=Path("dist"))
    args = parser.parse_args()
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    if args.tag != f"v{version}":
        raise SystemExit(f"Tag {args.tag!r} does not match Cargo version v{version}")
    binary_version = subprocess.check_output(
        [str(args.binary.resolve()), "--version"], text=True, encoding="utf-8", errors="replace"
    ).strip()
    if binary_version != f"gemlatch {version}":
        raise SystemExit(f"Binary version {binary_version!r} does not match Cargo version {version}")
    source_sha, source_dirty = source_state()
    args.output.mkdir(parents=True, exist_ok=True)
    output = args.output.resolve()
    name = f"gemlatch-{args.tag}-{args.platform}"
    windows = args.platform.startswith("windows")
    with tempfile.TemporaryDirectory(prefix="gemlatch-package-") as directory:
        base = Path(directory)
        package = base / name
        package.mkdir()
        executable = "gemlatch.exe" if windows else "gemlatch"
        shutil.copy2(args.binary, package / executable)
        (package / executable).chmod(0o755)
        for file in ("allowlist.toml", "README.md", "README.zh-CN.md", "LICENSE", "NOTICE"):
            shutil.copy2(ROOT / file, package / file)
        shutil.copytree(ROOT / "examples", package / "examples")
        (package / "examples/dispatch-delegate.sh").chmod(0o755)
        (package / "docs").mkdir()
        for document in (ROOT / "docs").glob("*.md"):
            shutil.copy2(document, package / "docs" / document.name)
        if windows:
            (package / "scripts").mkdir()
            for file in ("start.bat", "start-delegate.bat"):
                shutil.copy2(ROOT / "scripts" / file, package / file)
            for file in ("start.ps1", "stop.ps1", "rotate-key.ps1", "verify-public.ps1", "start-chrome.ps1"):
                shutil.copy2(ROOT / "scripts" / file, package / "scripts" / file)
            archive = Path(shutil.make_archive(str(output / name), "zip", base, name))
        else:
            archive = Path(shutil.make_archive(str(output / name), "gztar", base, name))
        unpacked = base / "unpacked"
        unpacked.mkdir()
        if windows:
            with zipfile.ZipFile(archive) as handle:
                handle.extractall(unpacked)
        else:
            with tarfile.open(archive) as handle:
                handle.extractall(unpacked, filter="data")
        extracted = unpacked / name
        # Run outside the source checkout; explicitly use only shipped config.
        log = output / f"{name}.smoke.log"
        subprocess.run([
            os.sys.executable, str(ROOT / "tests/http_smoke.py"), "--isolated",
            "--exe", str(extracted / executable), "--allowlist", str(extracted / "allowlist.toml"),
            "--log", str(log),
        ], cwd=unpacked, check=True)
        with archive.open("rb") as handle:
            digest = hashlib.file_digest(handle, "sha256").hexdigest()
        final_sha, final_dirty = source_state()
        if final_sha != source_sha:
            raise SystemExit("Source commit changed during archive verification")
        receipt = {"archive": archive.name, "sha256": digest, "tag": args.tag,
                   "sha": source_sha, "source_dirty": source_dirty or final_dirty,
                   "platform": args.platform, "smoke": "passed"}
        (output / f"{name}.verified.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    assert not base.exists(), "packaging temporary directory leaked"
    print(f"Verified final archive: {archive.name} ({digest})")


if __name__ == "__main__":
    main()
