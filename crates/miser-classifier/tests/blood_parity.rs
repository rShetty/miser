//! Differential tests for the native Blood classifier. CI builds it and
//! requires it to load; local runs without a built library may skip.

use std::path::Path;
use std::sync::Arc;

use miser_classifier::{ClassifierBackend, create_classifier};
use miser_types::{ChatCompletionRequest, ClassificationResult, ClassifierConfig};
use serde_json::{Value, json};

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
    serde_json::from_value(json!({
        "mode": "heuristic",
        "engine": engine,
    }))
    .expect("classifier config")
}

fn built_blood_classifier() -> Option<Arc<dyn ClassifierBackend>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let filename = format!(
        "{}miser_blood_classifier{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let mut config = config("blood");
    if std::env::var_os("MISER_BLOOD_CLASSIFIER_LIB").is_none() {
        let artifact = ["experiments/blood-classifier", "target/blood"]
            .into_iter()
            .map(|dir| root.join(dir).join(&filename))
            .find(|path| path.is_file());
        let Some(artifact) = artifact else {
            eprintln!("skipping: Blood classifier library has not been built");
            return None;
        };
        config.blood_lib = Some(artifact.to_str().expect("UTF-8 artifact path").to_owned());
    }
    Some(create_classifier(config).expect("load the built Blood classifier"))
}

#[tokio::test]
async fn blood_accepts_null_or_omitted_content_in_tool_turns() {
    let Some(blood) = built_blood_classifier() else {
        return;
    };
    let rust = create_classifier(config("rust")).unwrap();
    let mut raw = json!({
        "model": "auto",
        "messages": [
            {"role":"user", "content":"Hello"},
            {
                "role":"assistant",
                "content":null,
                "tool_calls":[{
                    "id":"call_1", "type":"function",
                    "function":{"name":"lookup", "arguments":"{}"}
                }]
            }
        ]
    });
    for content_omitted in [false, true] {
        if content_omitted {
            raw["messages"][1]
                .as_object_mut()
                .unwrap()
                .remove("content");
        }
        let request = serde_json::from_value(raw.clone()).unwrap();
        let expected = rust.classify(&request).await.unwrap();
        let actual = blood.classify(&request).await.unwrap();
        assert_eq!(
            actual.tier, expected.tier,
            "content omitted: {content_omitted}"
        );
    }
}

#[tokio::test]
async fn blood_and_rust_agree_on_the_heuristic_corpus() {
    let rust = match create_classifier(config("rust")) {
        Ok(c) => c,
        Err(e) => panic!("rust classifier: {e}"),
    };
    let Some(blood) = built_blood_classifier() else {
        return;
    };
    assert_eq!(blood.engine_name(), "blood");
    assert_eq!(blood.mode_name(), "heuristic");

    let mut mismatches = Vec::new();
    for (id, request) in load_corpus() {
        let expected: ClassificationResult = rust.classify(&request).await.expect("rust classify");
        let actual: ClassificationResult = blood.classify(&request).await.expect("blood classify");
        if expected.tier != actual.tier {
            mismatches.push(format!(
                "{id}: rust={:?} blood={:?}",
                expected.tier, actual.tier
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
