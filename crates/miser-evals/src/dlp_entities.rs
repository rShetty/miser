//! Compare lexical candidates with contextual scoring on exact labelled spans.
//! Each JSONL case has a detector, a slice (`explicit` or `ambiguous`), text,
//! and `expected` entries with a UTF-8 byte `start` and the expected span text.
//! Output is aggregate-only: no inputs, candidates, or labels are printed.

use miser_dlp::entities;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, hint::black_box, ops::Range, time::Instant};

const LATENCY_REPETITIONS: usize = 64;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Slice {
    Explicit,
    Ambiguous,
}

#[derive(Deserialize)]
struct Label {
    start: usize,
    text: String,
}

#[derive(Deserialize)]
struct Case {
    detector: String,
    slice: Slice,
    text: String,
    expected: Vec<Label>,
}

impl Case {
    fn spans(&self, line: usize) -> anyhow::Result<Vec<Range<usize>>> {
        let mut spans = Vec::with_capacity(self.expected.len());
        for label in &self.expected {
            let end = label.start.saturating_add(label.text.len());
            let span = label.start..end;
            anyhow::ensure!(
                !label.text.is_empty() && self.text.get(span.clone()) == Some(label.text.as_str()),
                "corpus line {line}: expected span does not match the source at its byte offset"
            );
            spans.push(span);
        }
        spans.sort_unstable_by_key(|span| span.start);
        anyhow::ensure!(
            spans.windows(2).all(|pair| pair[0].end <= pair[1].start),
            "corpus line {line}: expected spans overlap"
        );
        Ok(spans)
    }
}

#[derive(Default)]
struct Counts {
    cases: usize,
    tp: usize,
    fp: usize,
    missed: usize,
}

impl Counts {
    fn add(&mut self, tp: usize, predicted: usize, expected: usize) {
        self.cases += 1;
        self.tp += tp;
        self.fp += predicted - tp;
        self.missed += expected - tp;
    }

    fn report(self) -> Value {
        let rate = |denominator| match denominator {
            0 => None,
            denominator => Some(self.tp as f64 / denominator as f64),
        };
        json!({
            "cases": self.cases,
            "tp": self.tp,
            "fp": self.fp,
            "fn": self.missed,
            "precision": rate(self.tp + self.fp),
            "recall": rate(self.tp + self.missed),
        })
    }
}

#[derive(Default)]
struct Stage {
    all: Counts,
    ambiguous: Counts,
    latency_ns: Vec<u128>,
}

impl Stage {
    fn observe<I: Iterator<Item = Range<usize>>>(
        &mut self,
        expected: &[Range<usize>],
        slice: &Slice,
        repetitions: usize,
        scan: impl Fn() -> I,
    ) {
        let mut tp = 0;
        let mut predicted = 0;
        for span in scan() {
            predicted += 1;
            if let Ok(index) = expected.binary_search_by_key(&span.start, |label| label.start) {
                tp += usize::from(expected[index].end == span.end);
            }
        }
        self.all.add(tp, predicted, expected.len());
        if matches!(slice, Slice::Ambiguous) {
            self.ambiguous.add(tp, predicted, expected.len());
        }

        // Measure warmed, local detector calls only, after the quality pass.
        // Timing excludes corpus decoding, policy evaluation, and reporting.
        for _ in 0..repetitions {
            let start = Instant::now();
            black_box(scan().count());
            self.latency_ns.push(start.elapsed().as_nanos());
        }
    }

    fn report(mut self) -> Value {
        self.latency_ns.sort_unstable();
        let n = self.latency_ns.len();
        let percentile = |percent: usize| self.latency_ns[(n * percent).div_ceil(100) - 1];
        json!({
            "all": self.all.report(),
            "ambiguous": self.ambiguous.report(),
            "warm_latency_ns": {"samples": n, "p50": percentile(50), "p95": percentile(95)},
        })
    }
}

#[derive(Default)]
struct Detector {
    candidates: Stage,
    contextual: Stage,
}

fn evaluate(corpus: &str, repetitions: usize) -> anyhow::Result<Value> {
    let mut detectors = BTreeMap::<_, Detector>::new();
    let mut cases = 0;
    for (index, raw_line) in corpus.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line_number = index + 1;
        let case: Case = serde_json::from_str(line).map_err(|error| {
            anyhow::anyhow!(
                "corpus line {line_number}: invalid entity case at column {}",
                error.column()
            )
        })?;
        let detector = entities::NAMES
            .into_iter()
            .find(|name| *name == case.detector.as_str())
            .ok_or_else(|| anyhow::anyhow!("corpus line {line_number}: unknown entity detector"))?;
        let expected = case.spans(line_number)?;
        let stats = detectors.entry(detector).or_default();
        stats
            .candidates
            .observe(&expected, &case.slice, repetitions, || {
                entities::candidates(black_box(&case.text), detector)
            });
        stats
            .contextual
            .observe(&expected, &case.slice, repetitions, || {
                entities::find(black_box(&case.text), detector)
            });
        cases += 1;
    }
    anyhow::ensure!(cases != 0, "DLP entity corpus contains no cases");
    let reports: serde_json::Map<String, Value> = detectors
        .into_iter()
        .map(|(name, stats)| {
            let report = json!({
                "candidate_only": stats.candidates.report(),
                "contextual": stats.contextual.report(),
            });
            (name.to_owned(), report)
        })
        .collect();
    Ok(json!({"cases": cases, "detectors": reports}))
}

pub fn run(path: &str) -> anyhow::Result<()> {
    let corpus = std::fs::read_to_string(path)?;
    let result = evaluate(&corpus, LATENCY_REPETITIONS)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_context_improves_precision_without_discarding_the_ambiguous_slice() {
        let corpus = include_str!("../../../evals/dlp_entities.jsonl");
        let result = evaluate(corpus, 1).unwrap();
        for name in entities::NAMES {
            let report = &result["detectors"][name];
            let candidates = &report["candidate_only"]["ambiguous"];
            let contextual = &report["contextual"]["ambiguous"];
            assert!(contextual["recall"].as_f64().unwrap() >= 0.4, "{name}");
            assert!(
                contextual["precision"].as_f64().unwrap()
                    > candidates["precision"].as_f64().unwrap(),
                "{name}"
            );
        }
    }

    #[test]
    fn entity_eval_requires_exact_boundaries() {
        let corpus = r#"{"detector":"person_name","slice":"explicit","text":"Dear Serel Firwhistle,","expected":[{"start":11,"text":"Firwhistle"}]}"#;
        let result = evaluate(corpus, 1).unwrap();
        let stats = &result["detectors"]["person_name"]["contextual"]["all"];
        assert_eq!(
            (
                stats["tp"].as_u64(),
                stats["fp"].as_u64(),
                stats["fn"].as_u64()
            ),
            (Some(0), Some(1), Some(1))
        );
    }
}
