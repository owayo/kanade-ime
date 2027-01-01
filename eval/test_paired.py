import unittest

import paired
import paired_latency as latency


class PairedTests(unittest.TestCase):
    def test_same_total_can_hide_a_regression(self):
        rows = [
            {"truncated": False, "candidates": [{"value": "雨"}, {"value": "飴"}]},
            {"truncated": False, "candidates": [{"value": "川"}]},
        ]
        dataset = [("あめ", ["飴"]), ("かわ", ["川", "河"])]
        result = paired.measure(dataset, rows, {0}, ["x", "y"], {0})
        self.assertEqual(result["rust"], result["reference"])
        self.assertEqual(result["lost_rows"], [1])
        self.assertEqual(result["gained_rows"], [2])
        self.assertEqual(result["rust_top9"], 2)
        self.assertEqual(result["validation"], {"cases": 1, "reference": 0, "rust": 1})

    def test_no_partial_credit_for_incomplete_runs(self):
        for rows in [[], [{"truncated": True, "candidates": [{"value": "駅"}]}]]:
            with self.assertRaises(ValueError):
                paired.measure([("えき", ["駅"])], rows, set(), ["x"])

    def test_pattern_must_match_the_entire_sentence(self):
        self.assertTrue(paired.matches(["鳥が(飛ぶ|とぶ)"], "鳥がとぶ"))
        self.assertFalse(paired.matches(["鳥が(飛ぶ|とぶ)"], "鳥が飛ぶ空"))

    def test_latency_rejects_partial_or_mismatched_runs(self):
        header = {"connected_ms": 23, "backend": "rust"}
        metrics = {
            "dataset": latency.DATASET,
            "conversions": 10032,
            "display_correct": 9000,
            "page_correct": 10032,
            **{name: {"count": count, "p50": 1500, "p95": 2000, "p99": 3000}
               for name, count in latency.EVENTS.items()},
        }
        with self.assertRaises(ValueError):
            latency.validate("mozc", header, metrics)
        row = latency.validate("rust", header, metrics)
        summary = latency.summarize([{"rust": row, "mozc": row}] * 5)
        self.assertEqual(summary["rust"]["typing_us"]["p50"], 1.5)
        self.assertEqual(summary["faster_rust_pairs_p99"]["typing"], 0)
        self.assertEqual(summary["events_per_backend"]["enter"], 50160)
        metrics["space_ns"]["count"] -= 1
        with self.assertRaises(ValueError):
            latency.validate("rust", header, metrics)
