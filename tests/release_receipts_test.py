"""Exercise release rejection paths without publishing or launching services."""
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/verify_release_receipts.py"
SPEC = importlib.util.spec_from_file_location("release_archive", SCRIPT.with_name("release_archive.py"))
ARCHIVE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ARCHIVE)


class ReleaseReceiptTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="gemlatch-receipts-")
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        for platform in ("windows-x86_64", "linux-x86_64", "macos-aarch64"):
            extension = "zip" if platform.startswith("windows") else "tar.gz"
            name = f"gemlatch-v0.6.6-{platform}.{extension}"
            content = platform.encode()
            (self.root / name).write_bytes(content)
            (self.root / f"{platform}.verified.json").write_text(json.dumps({
                "archive": name, "sha256": hashlib.sha256(content).hexdigest(),
                "sha": "a" * 40, "source_dirty": False,
                "tag": "v0.6.6", "smoke": "passed", "platform": platform,
            }), encoding="utf-8")

    def verify(self, sha="a" * 40):
        return subprocess.run([sys.executable, str(SCRIPT), str(self.root), sha, "v0.6.6"],
                              capture_output=True).returncode

    def test_exact_three_archives_generate_checksums(self):
        self.assertEqual(self.verify(), 0)
        self.assertEqual(len((self.root / "SHA256SUMS.txt").read_text().splitlines()), 3)

    def test_different_commit_cannot_reuse_success(self):
        self.assertNotEqual(self.verify("b" * 40), 0)

    def test_changed_archive_cannot_reuse_receipt(self):
        next(self.root.glob("*.zip")).write_bytes(b"changed")
        self.assertNotEqual(self.verify(), 0)

    def test_missing_platform_blocks_release(self):
        next(self.root.glob("*.verified.json")).unlink()
        self.assertNotEqual(self.verify(), 0)

    def test_extra_archive_blocks_release(self):
        (self.root / "unverified.zip").write_bytes(b"extra")
        self.assertNotEqual(self.verify(), 0)

    def test_archive_cannot_stand_in_for_other_platform(self):
        windows = json.loads((self.root / "windows-x86_64.verified.json").read_text(encoding="utf-8"))
        linux_path = self.root / "linux-x86_64.verified.json"
        linux = json.loads(linux_path.read_text(encoding="utf-8"))
        linux.update(archive=windows["archive"], sha256=windows["sha256"])
        linux_path.write_text(json.dumps(linux), encoding="utf-8")
        self.assertNotEqual(self.verify(), 0)

    def test_unsuccessful_smoke_blocks_release(self):
        receipt_path = next(self.root.glob("*.verified.json"))
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
        receipt["smoke"] = "failed"
        receipt_path.write_text(json.dumps(receipt), encoding="utf-8")
        self.assertNotEqual(self.verify(), 0)

    def test_dirty_or_missing_source_evidence_blocks_release(self):
        receipt_path = next(self.root.glob("*.verified.json"))
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
        for value in (True, None, 0, "false"):
            with self.subTest(source_dirty=value):
                receipt["source_dirty"] = value
                receipt_path.write_text(json.dumps(receipt), encoding="utf-8")
                self.assertNotEqual(self.verify(), 0)
        del receipt["source_dirty"]
        receipt_path.write_text(json.dumps(receipt), encoding="utf-8")
        self.assertNotEqual(self.verify(), 0)


class SourceStateTests(unittest.TestCase):
    def test_tracks_staged_untracked_and_ignored_files(self):
        with tempfile.TemporaryDirectory(prefix="gemlatch-source-state-") as directory:
            root = Path(directory)

            def git(*arguments):
                return subprocess.check_output(["git", *arguments], cwd=root, stderr=subprocess.DEVNULL)

            git("init")
            git("config", "user.name", "Release test")
            git("config", "user.email", "release-test@example.invalid")
            (root / ".gitignore").write_text("/dist/\n", encoding="utf-8")
            source = root / "source.rs"
            source.write_text("original", encoding="utf-8")
            git("add", ".")
            git("-c", "commit.gpgsign=false", "commit", "-m", "fixture")
            with patch.object(ARCHIVE, "ROOT", root):
                sha, dirty = ARCHIVE.source_state()
                self.assertFalse(dirty)
                self.assertEqual(sha, git("rev-parse", "HEAD").decode().strip())
                (root / "dist").mkdir()
                (root / "dist/archive.zip").write_bytes(b"ignored output")
                self.assertFalse(ARCHIVE.source_state()[1])
                source.write_text("changed", encoding="utf-8")
                self.assertTrue(ARCHIVE.source_state()[1])
                git("add", "source.rs")
                self.assertTrue(ARCHIVE.source_state()[1])
                git("-c", "commit.gpgsign=false", "commit", "-m", "staged fixture")
                self.assertFalse(ARCHIVE.source_state()[1])
                (root / "new.rs").write_text("untracked source", encoding="utf-8")
                self.assertTrue(ARCHIVE.source_state()[1])


if __name__ == "__main__":
    unittest.main()
