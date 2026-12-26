//! Compare lexical candidates with contextual scoring on exact labelled spans.
//! Each JSONL case has a detector, a slice, text, and `expected` entries with a
//! UTF-8 byte `start` and the expected span text. The aggregate report evaluates
//! experimental lexical and contextual detection. The offline sample report
//! instead uses the in-memory DLP engine and emits offsets and timings only.

use miser_dlp::{DlpEngine, entities};
use miser_types::{DlpConfig, DlpDirection};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, hint::black_box, num::NonZeroUsize, ops::Range, time::Instant};

const LATENCY_REPETITIONS: usize = 64;
const PHONE: &str = "phone";
const ANALYZER_ONLY: [&str; 6] = [
    "date_of_birth",
    "iban",
    "us_bank_account",
    "us_passport",
    "in_passport",
    "medication_request",
];

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Slice {
    Explicit,
    Ambiguous,
    HardNegative,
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

fn labeled_fields(corpus: &str) -> impl Iterator<Item = anyhow::Result<(Case, usize)>> + '_ {
    corpus
        .lines()
        .map(str::trim)
        .enumerate()
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
        .map(|(index, line)| {
            let line_number = index + 1;
            let case: Case = serde_json::from_str(line).map_err(|error| {
                anyhow::anyhow!(
                    "corpus line {line_number}: invalid entity case at column {}",
                    error.column()
                )
            })?;
            anyhow::ensure!(
                !matches!(case.slice, Slice::HardNegative) || case.expected.is_empty(),
                "corpus line {line_number}: hard negative has expected spans"
            );
            Ok((case, line_number))
        })
}

fn evaluate(corpus: &str, repetitions: usize) -> anyhow::Result<Value> {
    let mut detectors = BTreeMap::<_, Detector>::new();
    let mut cases = 0;
    for field in labeled_fields(corpus) {
        let (case, line) = field?;
        let detector = entities::NAMES
            .into_iter()
            .find(|name| *name == case.detector.as_str())
            .ok_or_else(|| {
                anyhow::anyhow!("corpus line {line}: unknown lexical entity detector")
            })?;
        let expected = case.spans(line)?;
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

fn evaluate_samples(corpus: &str, repetitions: usize) -> anyhow::Result<Value> {
    let policies: serde_json::Map<_, _> = entities::NAMES
        .into_iter()
        .chain([PHONE])
        .map(|name| {
            (
                name.to_owned(),
                json!({"direction": "input", "experimental_pii": name != PHONE, "rules": [name]}),
            )
        })
        .collect();
    let config: DlpConfig = serde_json::from_value(json!({
        "mode": "monitor",
        "default_policy": PHONE,
        "include_spans": true,
        "max_scan_bytes": 1_048_576,
        "policies": policies,
    }))?;
    let engine = DlpEngine::compile(&config).map_err(anyhow::Error::msg)?;
    let mut fields = Vec::new();
    for field in labeled_fields(corpus) {
        let (mut case, line) = field?;
        case.spans(line)?;
        let detector = case.detector.as_str();
        let available = entities::NAMES.contains(&detector) || detector == PHONE;
        anyhow::ensure!(
            available || ANALYZER_ONLY.contains(&detector),
            "corpus line {line}: unknown entity detector"
        );
        let mut spans = Vec::new();
        let mut elapsed_ns = Vec::new();
        if available {
            let mut scan =
                || engine.inspect_text(detector, DlpDirection::Input, "content", &mut case.text);
            // Quality scan warms the same monitor policy before timing. It does not modify the field.
            spans.extend(
                scan()?
                    .findings
                    .into_iter()
                    .flat_map(|finding| finding.spans)
                    .map(|span| json!({"start": span.start, "end": span.start + span.len})),
            );
            elapsed_ns.reserve(repetitions);
            for _ in 0..repetitions {
                let start = Instant::now();
                black_box(scan()?);
                elapsed_ns.push(start.elapsed().as_nanos());
            }
        }
        fields.push(json!({
            "entity": detector, "available": available, "spans": spans, "elapsed_ns": elapsed_ns,
        }));
    }
    anyhow::ensure!(!fields.is_empty(), "DLP entity corpus contains no cases");
    Ok(json!({"fields": fields, "debug_assertions": cfg!(debug_assertions)}))
}

pub fn run(path: &str, samples: Option<NonZeroUsize>) -> anyhow::Result<()> {
    let corpus = std::fs::read_to_string(path)?;
    let result = match samples {
        Some(samples) => evaluate_samples(&corpus, samples.get())?,
        None => evaluate(&corpus, LATENCY_REPETITIONS)?,
    };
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
    fn samples_preserve_field_order_and_return_utf8_byte_ranges() {
        let corpus = r#"
            {"detector":"person_name","slice":"explicit","text":"🌿 Contact name: Ételine O’Nacre.","expected":[{"start":19,"text":"Ételine O’Nacre"}]}
            {"detector":"postal_address","slice":"ambiguous","text":"Use shelf 7 in aisle 13.","expected":[]}
            {"detector":"phone","slice":"explicit","text":"☎ Call (202) 555-0141.","expected":[{"start":9,"text":"(202) 555-0141"}]}
            {"detector":"phone","slice":"hard_negative","text":"Tracking ID 2025550141.","expected":[]}
            {"detector":"phone","slice":"hard_negative","text":"Build ID 202-555-0141.","expected":[]}
            {"detector":"date_of_birth","slice":"explicit","text":"Born on 1982-06-17.","expected":[{"start":8,"text":"1982-06-17"}]}
        "#;
        let result = evaluate_samples(corpus, 2).unwrap();
        let fields = result["fields"].as_array().unwrap();
        assert_eq!(fields[0]["entity"], "person_name");
        assert_eq!(fields[0]["spans"], json!([{"start": 19, "end": 37}]));
        assert_eq!(fields[0]["elapsed_ns"].as_array().unwrap().len(), 2);
        assert_eq!(fields[1]["entity"], "postal_address");
        assert_eq!(fields[1]["spans"], json!([]));
        assert_eq!(fields[2]["available"], true);
        assert_eq!(fields[2]["spans"], json!([{"start": 9, "end": 23}]));
        assert_eq!(fields[3]["spans"], json!([]));
        assert_eq!(fields[3]["elapsed_ns"].as_array().unwrap().len(), 2);
        assert_eq!(fields[4]["spans"], json!([{"start": 9, "end": 21}]));
        assert_eq!(fields[5]["available"], false);
        assert_eq!(fields[5]["spans"], json!([]));
        assert_eq!(fields[5]["elapsed_ns"], json!([]));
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
