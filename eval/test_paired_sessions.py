"""Prevent an old bundle running Rust from being counted as a Mozc sample."""

import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import paired_sessions as paired


class ComparisonTests(unittest.TestCase):
    def test_worker_must_be_beside_the_engine_and_belong_to_it(self):
        app = Path("/example/Test App.app/Contents/MacOS")
        engine = f"2 1 {app}/kanade-engine\n"
        worker = f"3 2 {app}/{paired.WORKER}\n"
        other = f"5 4 {app}/{paired.WORKER}\n"
        paired.verify_processes(engine + worker, 1, app, "mozc")
        paired.verify_processes(engine + other, 1, app, "rust")
        for table in (engine, engine + other, engine + f"6 2 /other/{paired.WORKER}",
                      engine + worker.replace("/example/", "/other/"), worker):
            with self.subTest(table=table), self.assertRaises(ValueError):
                paired.verify_processes(table, 1, app, "mozc")
        with self.assertRaises(ValueError):
            paired.verify_processes(engine + worker, 1, app, "rust")

    def test_clean_environment_and_require_explicit_worker(self):
        with tempfile.TemporaryDirectory() as root, patch.dict(
            os.environ, {"KANADE_USE_MOZC": "0", "KANADE_MOZC_WORKER": "unrelated"}
        ):
            folder = Path(root)
            rust = paired.environment(folder, "rust")
            self.assertNotIn("KANADE_USE_MOZC", rust)
            self.assertNotIn("KANADE_MOZC_WORKER", rust)
            with self.assertRaises(ValueError):
                paired.environment(folder, "mozc")
            (folder / paired.WORKER).touch()
            reference = paired.environment(folder, "mozc")
            self.assertEqual(reference["KANADE_USE_MOZC"], "1")
            self.assertEqual(reference["KANADE_MOZC_WORKER"], str(folder / paired.WORKER))
            with self.assertRaises(ValueError):
                paired.environment(folder, "rust")

    def test_reject_different_lengths_cases_counts_and_incomplete_runs(self):
        timings = {"p50": 100, "p95": 120, "p99": 160, "count": 10240}
        data = {"clients": 8, "length": "long", "conversions": 10240, "cases": "digest",
                "typing_ns": dict(timings, count=204800), "space_ns": timings, "enter_ns": timings}
        group = (8, "long")
        result = paired.summarize([{"rust": data, "mozc": data}], group)
        self.assertEqual(result["rust"]["typing_us"]["p99"], 0.16)
        for changes in ({"cases": "other"}, {"clients": 1}, {"length": "short"},
                        {"typing_ns": dict(timings, count=210000)}, {"conversions": 1},
                        {"space_ns": dict(timings, count=10239)}, {"enter_ns": dict(timings, p99=90)}):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                paired.summarize([{"rust": data, "mozc": {**data, **changes}}], group)

    def test_selection_requires_every_ack(self):
        data = {"selections": 10000, "select_ns": {"count": 10000, "p50": 3, "p95": 4, "p99": 6}}
        self.assertEqual(paired.validate(None, data), {"select": 10000})
        with self.assertRaises(ValueError):
            paired.validate(None, dict(data, selections=9999))
