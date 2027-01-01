"""Release checks must apply to both channels and to the actual retry target."""

import os
import unittest
from unittest.mock import patch

import check_tsumugi
from bundled_model import ROOT

HEAD = "a" * 40
MODEL = {"sha256": "b" * 64}
CHECK = f"{HEAD}:{MODEL['sha256']}:10000"


class PreflightTests(unittest.TestCase):
    def test_confirmation_is_bound_to_both_files_and_expires(self):
        check_tsumugi.verify(CHECK, HEAD, MODEL, 10001)
        for receipt in ("", "10000", CHECK + "0", CHECK + ":0", "c" + CHECK[1:]):
            with self.subTest(receipt=receipt), self.assertRaises(ValueError):
                check_tsumugi.verify(receipt, HEAD, MODEL, 10001)
        for now in (9999, 13601):
            with self.assertRaises(ValueError):
                check_tsumugi.verify(CHECK, HEAD, MODEL, now)
        with self.assertRaises(ValueError):
            check_tsumugi.verify(CHECK, HEAD, {"sha256": "c" * 64}, 10001)

    def test_resume_reads_the_lock_of_the_validated_tag(self):
        env = {
            "RESUME_REVISION": "deadbeef",
            "GITHUB_SHA": HEAD,
            "TSUMUGI_CHECK": CHECK,
        }
        with (
            patch.dict(os.environ, env),
            patch("time.time", return_value=10000),
            patch(
                "subprocess.check_output", return_value=b'[model.t]\nsha256="old"'
            ) as git,
            self.assertRaises(ValueError),
        ):
            check_tsumugi.main()
        git.assert_called_once_with(["git", "show", "deadbeef:locks/llm.lock.toml"])

    def test_both_channels_check_before_publication_or_version_changes(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf8")
        preview = workflow.split("\n  preview:\n")[1].split("\n  prepare-release:\n")[0]
        stable = workflow.split("\n  prepare-release:\n")[1].split("\n  build:\n")[0]
        for job, operation in (
            (preview, "gh release create"),
            (stable, "cargo xtask bump-version"),
        ):
            self.assertLess(job.index("check_tsumugi.py"), job.index(operation))
            self.assertIn("TSUMUGI_CHECK: ${{ vars.TSUMUGI_CHECK }}", job)
        self.assertIn("RESUME_REVISION: ${{ steps.resume.outputs.revision }}", stable)
        self.assertLess(
            stable.index("resume_release.py"), stable.index("check_tsumugi.py")
        )


if __name__ == "__main__":
    unittest.main()
