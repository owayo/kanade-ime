"""Check the order of CI steps and the link to release eligibility offline."""

import re
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
WORKFLOWS = SCRIPTS.parent / "workflows"


def job_steps(workflow, job):
    """Cut one job out of a workflow.

    Returns:
        The text between the name of the job and the next one.

    """
    text = (WORKFLOWS / workflow).read_text(encoding="utf-8")
    body = text.split(f"\n  {job}:\n", 1)[1]
    return re.split(r"\n  \S", body, maxsplit=1)[0]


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
        for job in ("preview", "prepare-release"):
            with self.subTest(job=job):
                steps = job_steps("release.yml", job)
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

    def test_the_retired_engine_is_refused_before_anything_is_installed(self):
        """The guard needs no tool, so that it reports before the long steps."""
        steps = job_steps("ci.yml", "quality")
        guard = steps.index("run: python3 .github/scripts/check_rust_only.py")
        self.assertLess(steps.index("actions/checkout@"), guard)
        self.assertLess(guard, steps.index("jdx/mise-action@"))

    def test_the_contracts_run_on_every_system(self):
        """The macOS job starts last, and the next push often cancels it."""
        self.assertIn("run: make contract ", job_steps("ci.yml", "quality"))
        build = " ".join(job_steps("ci.yml", "build").split())
        self.assertIn("run: make contract project-contract ", build)
        # PowerShell would hide a failure of any but the last of several lines.
        self.assertIn("run: >- cargo xtask contract && cargo run ", build)

    def test_the_conversion_dictionary_is_prepared_before_its_first_use(self):
        """Git tracks it compressed. A clean runner has no expanded copy."""
        prepare = "cargo xtask prepare"
        build = job_steps("ci.yml", "build")
        self.assertLess(
            build.index(prepare), build.index("cargo test --locked --workspace")
        )
        for script, use in (
            ("package-macos.sh", "cargo xtask bundle-macos"),
            ("package-windows.ps1", "cargo xtask stage-windows"),
        ):
            text = (SCRIPTS / script).read_text(encoding="utf-8")
            with self.subTest(script=script):
                self.assertLess(text.index(prepare), text.index(use))
