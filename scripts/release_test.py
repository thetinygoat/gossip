"""Run with uv run scripts/release_test.py."""

import hashlib
import json
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import release


HASHES = {
    "gossip-Darwin-arm64.tar.gz": "a" * 64,
    "gossip-Linux-aarch64.tar.gz": "b" * 64,
    "gossip-Linux-x86_64.tar.gz": "c" * 64,
}


class ReleaseTests(unittest.TestCase):
    def test_archive_contains_one_executable(self):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "gossip"
            binary.write_bytes(b"test executable")
            archive = Path(tmp) / "gossip.tar.gz"
            digest = release.package(binary, archive)
            self.assertEqual(digest, hashlib.sha256(archive.read_bytes()).hexdigest())
            with tarfile.open(archive) as tar:
                self.assertEqual(tar.getnames(), ["gossip"])
                self.assertEqual(tar.getmember("gossip").mode, 0o755)
                self.assertEqual(tar.extractfile("gossip").read(), binary.read_bytes())

    def test_formula_matches_release_assets(self):
        for version, tag in [("0.1.0", "v0.1"), ("0.1.1", "v0.1.1")]:
            text = release.formula(version, HASHES)
            for name, digest in HASHES.items():
                self.assertIn(f'/{tag}/{name}"\n    sha256 "{digest}"', text)

    def test_incomplete_release_cannot_update_tap(self):
        for bad in ("", "abc", "x" * 64):
            with self.assertRaises(SystemExit):
                release.formula("0.1.1", {**HASHES, "gossip-Linux-x86_64.tar.gz": bad})

    @patch("release.run")
    def test_mismatched_upload_stops_before_cloning_tap(self, run):
        run.return_value = json.dumps(
            {
                "isDraft": False,
                "isPrerelease": False,
                "assets": [
                    {"name": name, "state": "uploaded", "digest": f"sha256:{digest}"}
                    for name, digest in HASHES.items()
                ],
            }
        )
        with self.assertRaisesRegex(SystemExit, "checksums differ"):
            release.update_tap("0.1.1", {**HASHES, "gossip-Linux-aarch64.tar.gz": "d" * 64})
        self.assertEqual(run.call_count, 1)

    @patch("release.release_commit", return_value="other")
    @patch("release.run", side_effect=["v0.1", "original"])
    def test_never_moves_an_existing_tag(self, run, _head):
        with self.assertRaisesRegex(SystemExit, "different commit"):
            release.publish("0.1.0")
        self.assertEqual(run.call_count, 2)

    @patch("release.release_commit", return_value="head")
    @patch("release.build", return_value=(Path("dist"), HASHES))
    @patch("release.run", return_value="")
    @patch("release.update_tap")
    def test_publish_uploads_all_assets_before_updating_tap(self, tap, run, _build, _head):
        def check_upload(version, hashes):
            self.assertEqual(version, "0.1.1")
            self.assertEqual(hashes, HASHES)
            args = run.call_args.args
            self.assertEqual(args[:4], ("gh", "release", "create", "v0.1.1"))
            self.assertIn("--verify-tag", args)
            self.assertEqual(set(args[-4:]), {Path("dist") / name for name in [*HASHES, "SHA256SUMS"]})

        tap.side_effect = check_upload
        release.publish("0.1.1")
        tap.assert_called_once()
        self.assertIn(
            ("git", "push", "--atomic", "origin", "refs/heads/main", "refs/tags/v0.1.1"),
            [call.args for call in run.call_args_list],
        )


if __name__ == "__main__":
    unittest.main()
