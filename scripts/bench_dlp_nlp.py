#!/usr/bin/env python3
"""Compare pinned local Presidio weights with Miser's deterministic entity scanner.

Run with the Python environment installed for addons/presidio. Build miser-evals
(e.g. `cargo build --release -p miser-evals`) before running this script. Results
are aggregate JSON; text, labels, and individual findings are never emitted.
"""

import argparse
import hashlib
import importlib.metadata
import json
import logging
import math
import os
import platform
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CORPORA = {
    "existing": ROOT / "evals/dlp_entities.jsonl",
    "held_out": ROOT / "evals/dlp_nlp_cases.jsonl",
    "extended": ROOT / "evals/dlp_extended_nlp_cases.jsonl",
}
HARD_NEGATIVES = "hard_negatives"
BASELINE_ENTITIES = ("person_name", "postal_address", "phone")
ENTITIES = (*BASELINE_ENTITIES, "date_of_birth", "iban", "us_bank_account",
            "us_passport", "in_passport", "medication_request")
THREAD_ENV = (
    "OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS",
    "VECLIB_MAXIMUM_THREADS", "NUMEXPR_NUM_THREADS",
)
Span = tuple[int, int]


class BenchmarkError(Exception):
    pass


@dataclass(frozen=True, slots=True)
class Case:
    split: str
    slice: str
    entity: str
    text: str
    expected: frozenset[Span]
    char_at_byte: dict[int, int]


def load_corpus(path, split):
    raw = path.read_bytes()
    cases = []
    for line_no, line in enumerate(raw.decode("utf-8").split("\n"), 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        try:
            row = json.loads(line)
            entity = row["detector"]
            case_slice = row["slice"]
            text = row["text"]
            if entity not in ENTITIES or case_slice not in ("explicit", "ambiguous", "hard_negative"):
                raise ValueError
            encoded = text.encode("utf-8")
            char_at_byte = {0: 0}
            offset = 0
            for index, char in enumerate(text, 1):
                offset += len(char.encode("utf-8"))
                char_at_byte[offset] = index
            expected = []
            for label in row["expected"]:
                start = label["start"]
                label_bytes = label["text"].encode("utf-8")
                end = start + len(label_bytes)
                if (
                    type(start) is not int or not label_bytes
                    or start not in char_at_byte or end not in char_at_byte
                    or encoded[start:end] != label_bytes
                ):
                    raise ValueError
                expected.append((start, end))
            expected.sort()
            if (case_slice == "hard_negative" and expected
                    or any(left[1] > right[0] for left, right in zip(expected, expected[1:]))):
                raise ValueError
            cases.append(Case(split, case_slice, entity, text, frozenset(expected), char_at_byte))
        except (AttributeError, KeyError, TypeError, ValueError):
            raise BenchmarkError(f"invalid {split} corpus record on line {line_no}") from None
    if not cases:
        raise BenchmarkError(f"empty {split} corpus")
    return cases, {
        "sha256": hashlib.sha256(raw).hexdigest(),
        "fields": len(cases),
        "labeled_spans": sum(len(case.expected) for case in cases),
        "hard_negative_fields": sum(case.slice == "hard_negative" for case in cases),
    }


def read_spans(case, spans):
    offsets = set()
    for span in spans:
        start, end = span["start"], span["end"]
        if (
            type(start) is not int or type(end) is not int or start >= end
            or start not in case.char_at_byte or end not in case.char_at_byte
        ):
            raise BenchmarkError("scanner produced an invalid UTF-8 byte span")
        offsets.add((start, end))
    return offsets


def deterministic(binary, corpora, repetitions):
    debug_assertions = None
    rows = []
    for path, cases in corpora:
        try:
            proc = subprocess.run(
                [str(binary), "--dlp-entities-eval", str(path),
                 "--dlp-entities-samples", str(repetitions)],
                check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            )
            report = json.loads(proc.stdout)
            fields = report["fields"]
            debug_assertions = report["debug_assertions"]
            if len(fields) != len(cases):
                raise ValueError
            for case, row in zip(cases, fields, strict=True):
                available = case.entity in BASELINE_ENTITIES
                samples = row["elapsed_ns"]
                if (row["entity"] != case.entity or row["available"] is not available
                        or len(samples) != (repetitions if available else 0)
                        or (not available and row["spans"])):
                    raise ValueError
                rows.append((read_spans(case, row["spans"]), samples))
        except (OSError, subprocess.CalledProcessError, KeyError, TypeError, ValueError):
            raise BenchmarkError(
                "could not read deterministic results; rebuild miser-evals with entity sample support"
            ) from None
    return rows, debug_assertions


def recall_union(baseline, nlp):
    # Match the runtime policy for one rule without a custom allowlist: keep
    # deterministic findings, adding NLP spans not covered by a single one.
    if not baseline or not nlp:
        return baseline or nlp
    return baseline.union(
        (start, end) for start, end in nlp
        if not any(left <= start and end <= right for left, right in baseline)
    )


def covered_chars(case, spans):
    merged = []
    for start, end in sorted(spans):
        left, right = case.char_at_byte[start], case.char_at_byte[end]
        if merged and left <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(merged[-1][1], right))
        else:
            merged.append((left, right))
    return merged


def ratio(numerator, denominator):
    return numerator / denominator if denominator else None


def quality(cases, rows):
    tp = fp = missed = negative_fields = fp_on_negative = negative_fields_with_findings = 0
    overlap = expected_chars = predicted_chars = complete = labeled = 0
    for case, (predicted, _) in zip(cases, rows, strict=True):
        matches = len(case.expected & predicted)
        tp += matches
        fp += len(predicted) - matches
        missed += len(case.expected) - matches
        negative_fields += not case.expected
        if not case.expected:
            fp_on_negative += len(predicted)
            negative_fields_with_findings += bool(predicted)
        intervals = covered_chars(case, predicted)
        predicted_chars += sum(right - left for left, right in intervals)
        labeled += len(case.expected)
        for start, end in case.expected:
            left, right = case.char_at_byte[start], case.char_at_byte[end]
            length = right - left
            hit = sum(max(0, min(right, b) - max(left, a)) for a, b in intervals)
            expected_chars += length
            overlap += hit
            complete += hit == length
    return {
        "fields": len(cases),
        "negative_fields": negative_fields,
        "negative_fields_with_findings": negative_fields_with_findings,
        "false_positive_spans_on_negative_fields": fp_on_negative,
        "exact": {"tp": tp, "fp": fp, "fn": missed,
                  "precision": ratio(tp, tp + fp), "recall": ratio(tp, tp + missed)},
        "characters": {"covered_expected": overlap, "expected": expected_chars,
                       "extra_redacted": predicted_chars - overlap,
                       "precision": ratio(overlap, predicted_chars),
                       "recall": ratio(overlap, expected_chars)},
        "complete_coverage": {"covered_spans": complete, "labeled_spans": labeled,
                              "recall": ratio(complete, labeled)},
    }


def latency(rows):
    samples = sorted(sample for _, times in rows for sample in times)
    if not samples:
        return None
    return {"samples": len(samples), **{
        f"p{p}_ms": samples[math.ceil(len(samples) * p / 100) - 1] / 1_000_000
        for p in (50, 95)
    }}


def summarize(cases, rows, available=ENTITIES):
    summary = {}
    for entity in ENTITIES:
        entity_summary = summary[entity] = {}
        for split in ("all", *CORPORA, HARD_NEGATIVES):
            selected = [(case, row) for case, row in zip(cases, rows, strict=True)
                        if case.entity == entity and (
                            split in ("all", case.split)
                            or (split == HARD_NEGATIVES and case.slice == "hard_negative")
                        )]
            if selected:
                selected_cases, selected_rows = zip(*selected, strict=True)
                entity_summary[split] = {"available": entity in available,
                                         **quality(selected_cases, selected_rows),
                                         "warmed_latency": latency(selected_rows)}
    return summary


def load_model(service, model):
    try:
        return service.load_analyzer(model)
    except Exception:
        raise BenchmarkError(f"could not load pinned local model {model}") from None


def analyze(service, analyzer, fields):
    try:
        return service.analyze_fields(analyzer, fields)
    except Exception:
        raise BenchmarkError("the local analyzer failed on a synthetic field") from None


def compare_model(service, model, cases, baseline_rows, repetitions):
    analyzer = load_model(service, model)
    requests = [[{"text": case.text, "entities": [case.entity]}] for case in cases]
    for fields in requests:
        analyze(service, analyzer, fields)

    model_rows = []
    union_rows = []
    for case, (baseline, baseline_times), fields in zip(cases, baseline_rows, requests, strict=True):
        model_times = []
        union_times = []
        for index in range(repetitions):
            start = time.perf_counter_ns()
            findings = analyze(service, analyzer, fields)
            model_ns = time.perf_counter_ns() - start
            if len(findings) != 1 or any(span["entity"] != case.entity for span in findings[0]):
                raise BenchmarkError("Presidio did not return the requested field and entity")
            # Benchmark-only UTF-8 validation is not part of either call.
            predicted = read_spans(case, findings[0])
            model_times.append(model_ns)
            if baseline_times:
                start = time.perf_counter_ns()
                union = recall_union(baseline, predicted)
                union_times.append(baseline_times[index] + model_ns + (time.perf_counter_ns() - start))
        model_row = (predicted, model_times)
        model_rows.append(model_row)
        union_rows.append((union, union_times) if baseline_times else model_row)
    return {
        "weights_version": importlib.metadata.version(model),
        "default_score_threshold": analyzer.default_score_threshold,
        "model_only": summarize(cases, model_rows),
        "fallback_union": summarize(cases, union_rows),
    }


def cpu_description():
    if platform.system() == "Darwin":
        try:
            return subprocess.check_output(
                ["sysctl", "-n", "machdep.cpu.brand_string"],
                text=True, stderr=subprocess.DEVNULL,
            ).strip()
        except (OSError, subprocess.CalledProcessError):
            pass
    if platform.system() == "Linux":
        try:
            for line in Path("/proc/cpuinfo").read_text().splitlines():
                key, _, value = line.partition(":")
                if key.strip() in ("model name", "Hardware"):
                    return value.strip()
        except OSError:
            pass
    return platform.processor() or platform.machine()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline-bin", type=Path, default=ROOT / "target/release/miser-evals",
                        help="compiled miser-evals with offline entity sample support")
    parser.add_argument("--repetitions", type=int, default=8,
                        help="warmed calls per eligible field per stage (default: 8)")
    parser.add_argument("--model", action="append",
                        help="installed service model; repeat to compare selected weights "
                             "(default: all pinned service models)")
    args = parser.parse_args()
    if args.repetitions < 1:
        parser.error("--repetitions must be positive")

    for name in THREAD_ENV:
        os.environ[name] = "1"
    os.environ["TOKENIZERS_PARALLELISM"] = "false"
    logging.disable(logging.CRITICAL)
    sys.path.insert(0, str(ROOT / "addons/presidio"))
    try:
        import service

        models = dict.fromkeys(args.model or service.MODEL_NAMES)
        if not models.keys() <= set(service.MODEL_NAMES):
            raise BenchmarkError("--model must be one of " + ", ".join(service.MODEL_NAMES))
        torch_settings = None
        if "en_core_web_trf" in models:
            import torch

            torch.set_num_threads(1)
            torch.set_num_interop_threads(1)
            torch_settings = {"version": importlib.metadata.version("torch"),
                              "intraop_threads": torch.get_num_threads(),
                              "interop_threads": torch.get_num_interop_threads()}
        metadata = {}
        corpora = []
        cases = []
        for split, path in CORPORA.items():
            fields, metadata[split] = load_corpus(path, split)
            corpora.append((path, fields))
            cases.extend(fields)
        baseline, debug_assertions = deterministic(args.baseline_bin.resolve(), corpora,
                                                   args.repetitions)
        comparisons = {model: compare_model(service, model, cases, baseline, args.repetitions)
                       for model in models}
        result = {
            "corpora": metadata,
            "hardware": {"cpu": cpu_description(), "logical_cpus": os.cpu_count(),
                         "os": platform.platform()},
            "settings": {"python": platform.python_version(), "cpu_only": True,
                         "threads": {key: os.environ[key] for key in THREAD_ENV},
                         "tokenizers_parallelism": False, "torch": torch_settings,
                         "spacy": importlib.metadata.version("spacy"),
                         "presidio_analyzer": importlib.metadata.version("presidio-analyzer"),
                         "deterministic_debug_assertions": debug_assertions,
                         "repetitions_per_field": args.repetitions,
                         "deterministic_supported_entities": BASELINE_ENTITIES,
                         "presidio_supported_entities": ENTITIES},
            "method": [
                "Existing and held_out preserve the original corpora; existing is not a holdout "
                "for the deterministic scanner. Extended is a separate hand-labeled synthetic probe "
                "that labels whole addresses, while the older corpora label street lines. "
                "No corpus estimates production prevalence or represents multilingual traffic.",
                "Hard_negatives reports only explicitly marked lookalikes; these also count in "
                "extended and all. Reported precision on other splits includes ordinary negatives.",
                "Exact scores compare unique byte spans; character scores count Unicode code points, "
                "and complete coverage allows overlapping findings or over-redaction.",
                "One field and one target rule or entity per timed call. The scanner uses monitor "
                "policies with span output enabled. Analyzer settings are service defaults; no "
                "threshold or pipeline was selected on these scores.",
                "Warmed nearest-rank p50/p95 exclude startup, fixture I/O, HTTP/socket transport, "
                "and gateway processing. Union timing sums paired scanner and analyzer samples "
                "plus local span merge; it is not an end-to-end measurement.",
                "An unavailable deterministic entity produces no findings and has null latency; "
                "union results and timings for that entity are exactly model-only.",
            ],
            "deterministic": summarize(cases, baseline, BASELINE_ENTITIES),
            "models": comparisons,
        }
        print(json.dumps(result, indent=2))
    except BenchmarkError as exc:
        parser.exit(1, f"benchmark failed: {exc}\n")
    except ImportError:
        parser.exit(1, "benchmark failed: use the pinned Presidio service Python environment\n")


if __name__ == "__main__":
    main()
