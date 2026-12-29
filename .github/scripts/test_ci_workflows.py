"""Check the link between CI cancellation and release eligibility offline."""

import re
import unittest
from pathlib import Path

WORKFLOWS = Path(__file__).resolve().parents[1] / "workflows"


class WorkflowTests(unittest.TestCase):
    """Inspect the workflow definitions without executing their commands."""

    def test_ci_cancels_only_the_same_event_on_the_same_ref(self):
        """A manual check must leave push CI running on the same branch."""
        ci = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
        self.assertIn(
            "\nconcurrency:\n"
            "  group: check-${{ github.event_name }}-${{ github.ref }}\n"
            "  cancel-in-progress: true\n",
            ci,
        )

    def test_release_requires_successful_push_ci_for_this_commit(self):
        """Both channels must reject an empty list of matching runs."""
        release = (WORKFLOWS / "release.yml").read_text(encoding="utf-8")
        for job in ("preview", "prepare-release"):
            with self.subTest(job=job):
                body = release.split(f"\n  {job}:\n", 1)[1]
                steps = re.split(r"\n  \S", body, maxsplit=1)[0]
                self.assertIn(
                    'test "$GITHUB_REF" = "refs/heads/$DEFAULT_BRANCH"', steps
                )
                queries = re.findall(r"gh run list .*", steps)
                self.assertEqual(len(queries), 1)
                for option in (
                    "--workflow ci.yml",
                    '--branch "$DEFAULT_BRANCH"',
                    "--event push",
                    '--commit "$GITHUB_SHA"',
                    "--status success",
                ):
                    self.assertIn(f" {option} ", queries[0])
                if job == "preview":
                    self.assertIn('if ! [[ "$run_id" =~ ^[0-9]+$ ]]; then', steps)
                    self.assertIn("exit 1", steps)
                else:
                    self.assertIn("--jq 'length > 0'", queries[0])
                    self.assertIn(
                        'assert sys.stdin.read().strip() == "true"', queries[0]
                    )
