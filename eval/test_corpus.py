"""Tests for the external corpus check. No external data or MeCab required."""

import unittest

import corpus
import paired


class CorpusTests(unittest.TestCase):
    def test_readings_are_unique_and_fragments_keep_the_sentence_number(self):
        text = "# text = 紅茶を飲む、珈琲も飲む。\n1\t無視\n# text = 紅茶を飲む。"
        parts = list(corpus.fragments(text))
        self.assertEqual(len(parts), 3)
        dataset, groups = corpus.examples(
            parts, ["コウチャヲノム", "コーヒーモノム", "コウチャヲノム"]
        )
        self.assertEqual(groups, [0, 0])
        self.assertEqual(
            dataset,
            [("こうちゃをのむ", ["紅茶を飲む"]), ("こーひーものむ", ["珈琲も飲む"])],
        )

    def test_incomplete_readings_and_unsupported_characters(self):
        parts = [(0, "例")]
        with self.assertRaises(ValueError):
            corpus.examples(parts, [])
        for unsupported in ["短", "ァ" * 49, "アアアアヵ", "コレハ漢字", "ネコ"]:
            self.assertEqual(corpus.examples(parts, [unsupported]), ([], []))

    def test_opposite_outcomes_from_one_sentence_stay_together(self):
        self.assertEqual(corpus.sentence_interval({0}, {1}, [2, 2]), [0, 0])
        self.assertEqual(corpus.sentence_interval({0}, {1}, [2, 3]), [-100, 100])

    def test_exchanging_two_first_choices_fails_the_row_check(self):
        data = [("はし", ["橋"]), ("かき", ["柿"])]
        rows = [
            {"truncated": False, "candidates": [{"value": word}]}
            for word in ["箸", "柿"]
        ]
        scores = paired.measure(data, rows, {1}, [0, 0], previous_misses=[2])
        self.assertEqual(scores["lost_rows"], [])
        self.assertEqual(scores["rust_lost_rows"], [1])
        with self.assertRaises(ValueError):
            paired.measure(data, rows, {1}, [0, 0], previous_misses=[0])
