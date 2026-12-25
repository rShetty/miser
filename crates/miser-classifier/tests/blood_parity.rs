//! Differential test: the Rust classifier and the Blood classifier must agree
//! on the curated heuristic corpus. Skips when the Blood cdylib is not built
//! (`experiments/blood-classifier/build.sh`).

use miser_classifier::create_classifier;
use miser_types::{ChatCompletionRequest, ClassificationResult, ClassifierConfig};
use serde_json::Value;

fn load_corpus() -> Vec<(String, ChatCompletionRequest)> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../evals/cases.jsonl");
    let text = std::fs::read_to_string(path).expect("eval corpus");
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: Value = serde_json::from_str(line).expect("case json");
            let id = value["id"].as_str().unwrap_or("?").to_string();
            let request: ChatCompletionRequest =
                serde_json::from_value(value["request"].clone()).expect("case request");
            (id, request)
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

#[tokio::test]
async fn blood_and_rust_agree_on_the_heuristic_corpus() {
    let rust = match create_classifier(config("rust")) {
        Ok(c) => c,
        Err(e) => panic!("rust classifier: {e}"),
    };
    let blood = match create_classifier(config("blood")) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("skipping: Blood classifier library unavailable: {e}");
            return;
        }
    };

    let mut mismatches = Vec::new();
    for (id, request) in load_corpus() {
        let expected: ClassificationResult = rust.classify(&request).await.expect("rust classify");
        let actual: ClassificationResult = blood.classify(&request).await.expect("blood classify");
        if expected.tier != actual.tier {
            mismatches.push(format!(
                "{id}: rust={:?} blood={:?} (text={:?})",
                expected.tier, actual.tier, request.messages
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "Blood and Rust disagreed on {} case(s):\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}
