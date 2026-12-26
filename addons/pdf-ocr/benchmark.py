"""Benchmark English OCR on synthetic PDFs using Miser's actual DLP rules."""

from __future__ import annotations

import argparse
from collections import defaultdict
from dataclasses import dataclass
from importlib.metadata import version
import json
from math import ceil
from pathlib import Path
import platform
import resource
from statistics import median
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import perf_counter_ns

from fixtures import DETECTORS, FIXTURES, Fixture, make_pdf

COUNT_KEYS = ("tp", "fp", "fn", "tn")
Counts = dict[str, dict[str, int]]


class BenchmarkError(Exception):
    pass


@dataclass(slots=True)
class Sample:
    fixture: Fixture
    ocr_text: str
    metadata: dict
    elapsed_ns: int
    failed: bool


def _recognize_corpus(tessdata: Path, *, orientation: bool) -> list[Sample]:
    from ocr import OcrFailure, recognize

    samples = []
    for name, fixture in FIXTURES.items():
        pdf = make_pdf(fixture)
        failure = None
        started = perf_counter_ns()
        try:
            pixels, pages = recognize(pdf, tessdata, orientation=orientation)
        except OcrFailure as error:
            failure = error.code
            pixels, pages = None, []
        elapsed_ns = perf_counter_ns() - started
        samples.append(Sample(fixture, "\n".join(pages), {
            "name": name,
            "fixture_class": fixture.fixture_class,
            "page_dimensions_pt": fixture.page_dimensions_pt,
            "raster_dimensions_px": fixture.raster_dimensions_px,
            "pdf_bytes": len(pdf),
            "ocr_pages": len(pages),
            "ocr_pixels": pixels,
            "ocr_failure": failure,
            "ocr_ms": round(elapsed_ns / 1_000_000, 3),
        }, elapsed_ns, failure is not None))
    return samples


def _evaluate(binary: Path, path: Path, samples: list[Sample], *, source: bool) -> Counts:
    with path.open("w", encoding="utf-8") as cases:
        for sample in samples:
            text = sample.fixture.source_text if source else sample.ocr_text
            for detector in DETECTORS:
                cases.write(json.dumps({
                    "detector": detector,
                    "text": text,
                    "expected": detector in sample.fixture.expected,
                }) + "\n")
    try:
        result = subprocess.run(
            [str(binary), "--dlp-eval", str(path)],
            check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, encoding="utf-8",
        )
    except OSError:
        raise BenchmarkError("could not execute miser-evals") from None
    except subprocess.CalledProcessError as error:
        raise BenchmarkError(f"miser-evals exited with status {error.returncode}") from None

    try:
        detectors = json.loads(result.stdout)["detectors"]
        counts = {
            detector: {key: detectors[detector][key] for key in COUNT_KEYS}
            for detector in DETECTORS
        }
        if any(type(n) is not int or n < 0 for rule in counts.values() for n in rule.values()):
            raise ValueError
        if any(sum(rule.values()) != len(samples) for rule in counts.values()):
            raise ValueError
    except (ValueError, TypeError, KeyError):
        raise BenchmarkError("miser-evals returned invalid detector counts") from None
    return counts


def _quality(counts: Counts) -> dict:
    detectors = {}
    for detector, rule in counts.items():
        tp, fp, fn, tn = (rule[key] for key in COUNT_KEYS)
        detectors[detector] = {
            **rule,
            "precision": tp / (tp + fp) if tp + fp else 1.0,
            "recall": tp / (tp + fn) if tp + fn else 1.0,
            "false_positive_rate": fp / (fp + tn) if fp + tn else None,
        }
    return {"cases": sum(sum(rule.values()) for rule in counts.values()), "detectors": detectors}


def _sum_counts(parts: list[Counts]) -> Counts:
    return {
        detector: {key: sum(part[detector][key] for part in parts) for key in COUNT_KEYS}
        for detector in DETECTORS
    }


def _coverage(samples: list[Sample]) -> dict:
    timings = sorted(sample.elapsed_ns for sample in samples)
    return {
        "documents": len(samples),
        "pages": len(samples),  # Each generated PDF has one page.
        "ocr_failures": sum(sample.failed for sample in samples),
        "ocr_timing_ms": {
            "samples": len(timings),
            "p50": round(median(timings) / 1_000_000, 3),
            "p95": round(timings[ceil(len(timings) * 0.95) - 1] / 1_000_000, 3),
        },
    }


def benchmark(binary: Path, tessdata: Path, *, orientation: bool) -> dict:
    wheels = {package: version(package) for package in ("Pillow", "pypdfium2", "tesserocr")}
    samples = _recognize_corpus(tessdata, orientation=orientation)
    rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    rss_bytes = rss if sys.platform == "darwin" else rss * 1024

    groups = defaultdict(list)
    for sample in samples:
        groups[sample.fixture.fixture_class].append(sample)
    by_class = {}
    source_counts, ocr_counts = [], []
    with TemporaryDirectory(prefix="miser-pdf-ocr-") as directory:
        path = Path(directory) / "cases.jsonl"
        for fixture_class, members in groups.items():
            source_counts.append(_evaluate(binary, path, members, source=True))
            ocr_counts.append(_evaluate(binary, path, members, source=False))
            by_class[fixture_class] = {
                **_coverage(members),
                "source_text": _quality(source_counts[-1]),
                "ocr": _quality(ocr_counts[-1]),
            }
    return {
        "language": "eng",
        "orientation": orientation,
        "environment": {
            "python": platform.python_version(),
            "system": platform.system(),
            "machine": platform.machine(),
            "wheel_versions": wheels,
        },
        "peak_rss_bytes": rss_bytes,
        **_coverage(samples),
        "source_text": _quality(_sum_counts(source_counts)),
        "ocr": _quality(_sum_counts(ocr_counts)),
        "by_class": by_class,
        "fixtures": [sample.metadata for sample in samples],
    }


def main() -> None:
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog=(
            "Example: python benchmark.py --miser-evals ../../target/release/miser-evals "
            "--tessdata /path/to/tessdata. Writes metadata-only JSON with source and OCR "
            "DLP metrics, per-PDF OCR timings (median and nearest-rank p95), and Python "
            "process peak RSS (excluding miser-evals). OCR failures are scored as empty text."
        ),
    )
    parser.add_argument("--miser-evals", type=Path, required=True, help="path to the built miser-evals executable")
    parser.add_argument("--tessdata", type=Path, required=True, help="directory of pinned Tesseract language data")
    parser.add_argument("--no-orientation", action="store_true", help="compare against Tesseract AUTO without OSD")
    args = parser.parse_args()
    orientation = not args.no_orientation
    models = ("eng.traineddata", "osd.traineddata") if orientation else ("eng.traineddata",)
    for model in models:
        if not (args.tessdata / model).is_file():
            parser.error(f"--tessdata must contain {model}")
    try:
        report = benchmark(args.miser_evals.resolve(), args.tessdata.resolve(), orientation=orientation)
    except BenchmarkError as error:
        parser.exit(1, f"benchmark failed: {error}\n")
    except ImportError:
        parser.exit(1, "benchmark failed: use the PDF OCR addon's pinned Python environment\n")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
