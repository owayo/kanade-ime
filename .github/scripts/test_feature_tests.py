"""Guard against Cargo passing an empty selection of tests."""

import io
import subprocess
import unittest
from contextlib import redirect_stdout
from unittest.mock import patch

import feature_tests


class FeatureTests(unittest.TestCase):
    """Exercise the runner without compiling native dependencies."""

    def run_suite(self, output, code=0):
        """Run with simulated output.

        Returns:
            The argument list passed to Cargo.

        """
        with (
            patch("feature_tests.subprocess.run") as run,
            redirect_stdout(io.StringIO()),
        ):
            run.return_value = subprocess.CompletedProcess([], code, stdout=output)
            feature_tests.check("learning")
            return run.call_args.args[0]

    def test_rejects_empty_and_ignored_only_selections(self):
        """An ignored test is not evidence that its feature works."""
        for text in ("", "running 0 tests", "test result: ok. 0 passed; 1 ignored"):
            with self.subTest(text=text), self.assertRaises(SystemExit):
                self.run_suite(text)

    def test_a_cargo_failure_cannot_be_hidden_by_a_passing_test(self):
        """Preserve the command's failure even after an earlier success."""
        with self.assertRaises(SystemExit):
            self.run_suite("test result: ok. 1 passed; 0 failed", code=101)

    def test_requires_the_specific_dictionary_test(self):
        """Check the correction contract independently of other dictionary tests."""
        args = self.run_suite("test result: ok. 1 passed; 0 failed")
        self.assertIn("--locked", args)
        self.assertIn("--ignored", args)
        self.assertIn("--exact", args)
        self.assertIn(
            "dictionary_correction_persists_after_ack_and_is_revoked_after_deletion",
            args,
        )
