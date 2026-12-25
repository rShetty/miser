//! Benchmark the Rust and Blood classifiers on the same corpus.
//!
//! Run with the Blood cdylib present (see `experiments/blood-classifier/build.sh`):
//! `cargo run --release --example bench_engines -p miser-classifier -- [iterations]`

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use miser_classifier::{ClassifierBackend, create_classifier};
use miser_types::{ChatCompletionRequest, ClassifierConfig, ComplexityTier};
use serde_json::Value;

fn load_corpus() -> Vec<ChatCompletionRequest> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../evals/cases.jsonl");
    let text = std::fs::read_to_string(path).expect("eval corpus");
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: Value = serde_json::from_str(line).expect("case json");
            serde_json::from_value(value["request"].clone()).expect("case request")
        })
        .collect()
}

fn config(engine: &str) -> ClassifierConfig {
    serde_json::from_value(serde_json::json!({
        "mode": "heuristic",
        "engine": engine,
    }))
    .expect("classifier config")
}

async fn run(
    classifier: &Arc<dyn ClassifierBackend>,
    corpus: &[ChatCompletionRequest],
    iterations: u64,
) -> (f64, Vec<ComplexityTier>) {
    for request in corpus {
        let _ = classifier.classify(request).await.expect("warmup");
    }
    let started = Instant::now();
    let mut last = Vec::with_capacity(corpus.len());
    for _ in 0..iterations {
        last.clear();
        for request in corpus {
            let result = classifier.classify(request).await.expect("classify");
            last.push(result.tier);
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let calls = (iterations * corpus.len() as u64) as f64;
    (elapsed / calls * 1e6, last)
}

#[tokio::main]
async fn main() {
    let iterations: u64 = std::env::args()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let corpus = load_corpus();
    println!("corpus: {} cases, {} iterations", corpus.len(), iterations);

    let rust = create_classifier(config("rust")).expect("rust classifier");
    let (rust_us, rust_tiers) = run(&rust, &corpus, iterations).await;
    println!("rust : {rust_us:.2} us/classification");

    match create_classifier(config("blood")) {
        Ok(blood) => {
            let (blood_us, blood_tiers) = run(&blood, &corpus, iterations).await;
            println!("blood: {blood_us:.2} us/classification (includes cdylib call)");
            let mismatches = rust_tiers
                .iter()
                .zip(blood_tiers.iter())
                .filter(|(a, b)| a != b)
                .count();
            println!("tier mismatches: {mismatches}/{}", corpus.len());
        }
        Err(e) => println!("blood: unavailable ({e})"),
    }
}
