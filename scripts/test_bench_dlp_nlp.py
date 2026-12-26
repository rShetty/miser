import tempfile
import unittest
from pathlib import Path

from bench_dlp_nlp import (
    BASELINE_ENTITIES,
    BenchmarkError,
    load_corpus,
    quality,
    read_spans,
    recall_union,
    summarize,
)


class BenchmarkMetricsTest(unittest.TestCase):
    def load(self, row, split="held_out"):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "synthetic.jsonl"
            path.write_text(row + "\n", encoding="utf-8")
            return load_corpus(path, split)[0][0]

    def test_union_covers_a_unicode_label_with_partial_spans(self):
        case = self.load(
            '{"detector":"person_name","slice":"explicit","text":"🌿 Éva Glin",'
            '"expected":[{"start":5,"text":"Éva Glin"}]}'
        )
        baseline = {(4, 9)}
        nlp = {(5, 8), (8, 14)}
        result = quality([case], [(recall_union(baseline, nlp), [])])
        self.assertEqual(result["exact"], {"tp": 0, "fp": 2, "fn": 1, "precision": 0, "recall": 0})
        self.assertEqual(result["characters"]["covered_expected"], 8)
        self.assertEqual(result["characters"]["extra_redacted"], 1)
        self.assertEqual(result["complete_coverage"]["recall"], 1)
        self.assertEqual(result["false_positive_spans_on_negative_fields"], 0)

    def test_rejects_offsets_inside_a_multibyte_character(self):
        case = self.load(
            '{"detector":"person_name","slice":"ambiguous","text":"Élan",'
            '"expected":[]}'
        )
        with self.assertRaises(BenchmarkError):
            read_spans(case, [{"start": 1, "end": 5}])
        result = quality([case], [(read_spans(case, [{"start": 0, "end": 5}]), [])])
        self.assertEqual(result["negative_fields_with_findings"], 1)
        self.assertEqual(result["false_positive_spans_on_negative_fields"], 1)
        self.assertEqual(result["characters"]["extra_redacted"], 4)
        self.assertIsNone(result["exact"]["recall"])

    def test_report_distinguishes_phone_false_positives_from_an_unavailable_baseline(self):
        positive = self.load(
            '{"detector":"phone","slice":"explicit","text":"☎ Call (202) 555-0141.",'
            '"expected":[{"start":9,"text":"(202) 555-0141"}]}',
            "extended",
        )
        lookalike = self.load(
            '{"detector":"phone","slice":"hard_negative","text":"Build ID 202-555-0141.",'
            '"expected":[]}',
            "extended",
        )
        unavailable = self.load(
            '{"detector":"date_of_birth","slice":"explicit","text":"Born on 1982-06-17.",'
            '"expected":[{"start":8,"text":"1982-06-17"}]}',
            "extended",
        )
        # The built-in phone regex matches a formatted build ID as well as a phone number.
        rows = [({(9, 23)}, [1_000, 51_000]), ({(9, 21)}, [2_000, 3_000]), (set(), [])]
        report = summarize([positive, lookalike, unavailable], rows, BASELINE_ENTITIES)
        phone = report["phone"]["extended"]
        self.assertTrue(phone["available"])
        self.assertEqual(phone["exact"], {"tp": 1, "fp": 1, "fn": 0, "precision": 0.5, "recall": 1})
        self.assertEqual(phone["complete_coverage"]["recall"], 1)
        self.assertEqual(phone["warmed_latency"], {"samples": 4, "p50_ms": 0.002, "p95_ms": 0.051})
        hard_negatives = report["phone"]["hard_negatives"]
        self.assertEqual(hard_negatives["false_positive_spans_on_negative_fields"], 1)
        self.assertIsNone(hard_negatives["exact"]["recall"])
        birth = report["date_of_birth"]["extended"]
        self.assertFalse(birth["available"])
        self.assertEqual(birth["exact"], {"tp": 0, "fp": 0, "fn": 1, "precision": None, "recall": 0})
        self.assertEqual(birth["complete_coverage"]["recall"], 0)
        self.assertIsNone(birth["warmed_latency"])


if __name__ == "__main__":
    unittest.main()
