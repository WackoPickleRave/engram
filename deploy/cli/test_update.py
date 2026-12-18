"""Unit tests for `./engram update` release tag selection, --version, and --nightly."""

from __future__ import annotations

import io
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

from deploy.cli.engram_cli import (
    _git_head_sha,
    _git_update_checkout,
    build_parser,
    main,
    parse_semver_tag,
    resolve_requested_tag,
    select_latest_release_tag,
)


def _git(cwd: Path, *args: str) -> str:
    res = subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        capture_output=True,
        text=True,
        check=True,
    )
    return res.stdout.strip()


class UpdateSelectionTests(unittest.TestCase):
    def test_parse_and_select_latest_release_prefers_stable_semver(self) -> None:
        self.assertEqual(parse_semver_tag("v0.2.1"), (0, 2, 1, ""))
        self.assertEqual(parse_semver_tag("1.10.0-rc1"), (1, 10, 0, "rc1"))
        self.assertIsNone(parse_semver_tag("not-a-tag"))

        tags = ["v0.1.0", "v0.2.0", "v0.10.0", "v0.2.1", "v1.0.0-rc1", "misc"]
        self.assertEqual(select_latest_release_tag(tags), "v0.10.0")
        self.assertEqual(select_latest_release_tag(["v0.1.0-alpha", "v0.2.0-rc1"]), "v0.2.0-rc1")
        self.assertIsNone(select_latest_release_tag(["misc", "backup"]))

    def test_resolve_requested_tag_handles_optional_v_prefix(self) -> None:
        tags = ["v0.1.0", "v0.2.0", "0.3.0"]
        self.assertEqual(resolve_requested_tag("v0.2.0", tags), "v0.2.0")
        self.assertEqual(resolve_requested_tag("0.2.0", tags), "v0.2.0")
        self.assertEqual(resolve_requested_tag("v0.3.0", tags), "0.3.0")
        self.assertEqual(resolve_requested_tag("0.3.0", tags), "0.3.0")
        self.assertIsNone(resolve_requested_tag("0.9.9", tags))

    def test_parser_update_flags_are_mutually_exclusive(self) -> None:
        parser = build_parser()
        ns_default = parser.parse_args(["update"])
        self.assertIsNone(ns_default.version)
        self.assertFalse(ns_default.nightly)

        ns_ver = parser.parse_args(["update", "--version", "0.2.0"])
        self.assertEqual(ns_ver.version, "0.2.0")
        self.assertFalse(ns_ver.nightly)

        ns_nightly = parser.parse_args(["update", "--nightly"])
        self.assertTrue(ns_nightly.nightly)
        self.assertIsNone(ns_nightly.version)

        ns_master = parser.parse_args(["update", "--master"])
        self.assertTrue(ns_master.nightly)

        with self.assertRaises(SystemExit):
            parser.parse_args(["update", "--version", "0.2.0", "--nightly"])

    def test_git_update_checkout_latest_specific_nightly_and_dirty_guard(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            remote = root / "remote.git"
            work = root / "seed"
            clone = root / "clone"

            _git(root, "init", "--bare", str(remote))
            _git(root, "init", "-b", "main", str(work))
            _git(work, "config", "user.email", "test@example.com")
            _git(work, "config", "user.name", "Test")
            _git(work, "remote", "add", "origin", str(remote))

            # Commit 1 -> v0.1.0
            (work / "file.txt").write_text("v1\n", encoding="utf-8")
            _git(work, "add", "file.txt")
            _git(work, "commit", "-m", "c1")
            sha_v1 = _git(work, "rev-parse", "HEAD")
            _git(work, "tag", "v0.1.0")

            # Commit 2 -> v0.2.0
            (work / "file.txt").write_text("v2\n", encoding="utf-8")
            _git(work, "commit", "-am", "c2")
            sha_v2 = _git(work, "rev-parse", "HEAD")
            _git(work, "tag", "v0.2.0")

            # Commit 3 -> unreleased on main (nightly)
            (work / "file.txt").write_text("nightly\n", encoding="utf-8")
            _git(work, "commit", "-am", "c3")
            sha_main = _git(work, "rev-parse", "HEAD")

            _git(work, "push", "-u", "origin", "main", "--tags")
            _git(root, "clone", str(remote), str(clone))

            # 1. Default update -> latest release v0.2.0 (not unreleased main)
            rc, label = _git_update_checkout(cwd=clone)
            self.assertEqual(rc, 0)
            self.assertIn("v0.2.0", label)
            self.assertEqual(_git_head_sha(cwd=clone), sha_v2)

            # 2. Specific version without `v` prefix -> v0.1.0
            rc, label = _git_update_checkout(version="0.1.0", cwd=clone)
            self.assertEqual(rc, 0)
            self.assertIn("v0.1.0", label)
            self.assertEqual(_git_head_sha(cwd=clone), sha_v1)

            # 3. Unknown version fails cleanly
            rc, _ = _git_update_checkout(version="9.9.9", cwd=clone)
            self.assertNotEqual(rc, 0)
            self.assertEqual(_git_head_sha(cwd=clone), sha_v1)

            # 4. Nightly switches back to main at latest commit
            rc, label = _git_update_checkout(nightly=True, cwd=clone)
            self.assertEqual(rc, 0)
            self.assertIn("nightly", label)
            self.assertEqual(_git_head_sha(cwd=clone), sha_main)

            # 5. Dirty working tree is refused
            (clone / "file.txt").write_text("dirty\n", encoding="utf-8")
            rc, _ = _git_update_checkout(cwd=clone)
            self.assertNotEqual(rc, 0)

    def test_default_no_args_and_help_command(self) -> None:
        buf_empty = io.StringIO()
        with redirect_stdout(buf_empty):
            rc_empty = main([])
        self.assertEqual(rc_empty, 0)
        self.assertIn("update --nightly", buf_empty.getvalue())
        self.assertIn("station setup", buf_empty.getvalue())

        buf_help = io.StringIO()
        with redirect_stdout(buf_help):
            rc_help = main(["help"])
        self.assertEqual(rc_help, 0)
        self.assertEqual(buf_help.getvalue(), buf_empty.getvalue())

        buf_topic = io.StringIO()
        with redirect_stdout(buf_topic):
            rc_topic = main(["help", "update"])
        self.assertEqual(rc_topic, 0)
        self.assertIn("--version", buf_topic.getvalue())
        self.assertIn("--nightly", buf_topic.getvalue())


if __name__ == "__main__":
    unittest.main()
