"""Check what the guard refuses, and that this checkout passes it."""

import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import check_rust_only

CLEAN = {
    "mise.toml": '[tools]\nrust = "1"\n',
    "mise.lock": '[[tools.rust]]\nversion = "1"\n',
    "Cargo.lock": '[[package]]\nname = "kanade-engine"\n',
    ".github/workflows/ci.yml": "jobs:\n  quality:\n    steps: []\n",
}


class RustOnlyTests(unittest.TestCase):
    """Describe a small checkout by its files and by what Git lists."""

    def setUp(self):
        """Create a checkout that passes."""
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        for path, text in CLEAN.items():
            self.write(path, text)

    def write(self, path, text):
        """Replace one file of the checkout."""
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_text(text, encoding="utf-8")

    def test_notices_and_history_may_name_the_source_of_the_dictionary(self):
        """The converter's public dictionary data keeps its attribution."""
        self.write("crates/kanade-engine/build.rs", "// Dictionary data from Mozc\n")
        entries = [
            ("100644", "data/LICENSE.mozc"),
            ("100644", "docs/adr/0031-retire-mozc.md"),
            ("100644", "crates/kanade-engine/build.rs"),
        ]
        self.assertEqual(check_rust_only.findings(self.root, entries), [])

    def test_platform_tests_cannot_require_the_retired_worker(self):
        """Catch dependencies even when the current OS skips the test."""
        path = "crates/kanade-tip/src/native/host.rs"
        for marker in (
            "KANADE_MOZC_WORKER",
            "kanade-mozc-worker.exe",
            "../../artifacts/mozc/worker",
        ):
            with self.subTest(marker=marker):
                self.write(path, f'#![cfg(windows)]\nconst PATH: &str = "{marker}";\n')
                (found,) = check_rust_only.findings(self.root, [("100644", path)])
                self.assertTrue(found.startswith(f"{path}: "))

    def test_submodules_sources_and_bazel_files_are_refused(self):
        """One returning file is enough, whatever else the checkout has."""
        for entry in (
            ("160000", "third_party/mozc"),
            ("160000", "third_party/other"),
            ("100644", ".gitmodules"),
            ("100644", "mozc-worker/worker_main.cc"),
            ("100644", "crates/kanade-mozc/src/lib.rs"),
            ("100644", "tools/MODULE.bazel"),
            ("100644", ".bazelrc"),
            ("100644", "tools/rules.bzl"),
            ("100644", "tools/BUILD"),
        ):
            with self.subTest(entry=entry):
                (found,) = check_rust_only.findings(self.root, [entry])
                self.assertTrue(found.startswith(f"{entry[1]}: "))

    def test_tools_packages_and_workflow_steps_are_refused(self):
        """A regenerated lock or a copied job must not bring the build back."""
        workflow = ".github/workflows/ci.yml"
        for path, text in (
            ("mise.toml", '[tools]\nbazelisk = "1"\n'),
            ("mise.toml", '[tools]\n[env]\nUSE_BAZEL_VERSION = "9"\n'),
            ("mise.lock", '[[tools.bazelisk]]\nversion = "1"\n'),
            ("Cargo.lock", '[[package]]\nname = "kanade-mozc"\n'),
            (workflow, "        with:\n          submodules: recursive\n"),
            (workflow, "        run: bazelisk build //:worker\n"),
            (workflow, "        run: ./artifacts/Mozc/worker\n"),
        ):
            self.write(path, text)
            with self.subTest(path=path, text=text):
                (found,) = check_rust_only.findings(self.root, [])
                self.assertTrue(found.startswith(f"{Path(path).name}: "))
            self.write(path, CLEAN[path])

    def test_a_deletion_counts_before_it_is_staged(self):
        """Git still lists a deleted file until the deletion is staged."""
        listing = "100644 0123 0\tmise.toml\x00160000 4567 0\tthird_party/mozc\x00"
        with patch.object(
            check_rust_only.subprocess, "check_output", return_value=listing
        ):
            entries = check_rust_only.tracked(self.root)
            self.assertEqual(entries, [("100644", "mise.toml")])
            # CI leaves the directory of a submodule empty.
            (self.root / "third_party/mozc").mkdir(parents=True)
            self.assertIn(
                ("160000", "third_party/mozc"), check_rust_only.tracked(self.root)
            )

    def test_this_checkout_uses_rust_only(self):
        """Run the same check as CI, so that make ci reports it first."""
        root = check_rust_only.ROOT
        entries = check_rust_only.tracked(root)
        self.assertEqual(check_rust_only.findings(root, entries), [])
