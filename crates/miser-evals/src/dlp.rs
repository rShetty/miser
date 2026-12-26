use miser_dlp::DlpEngine;
use miser_types::{DlpConfig, DlpDirection, GatewayConfig};
use serde_json::{Value, json};

/// Inspect `text` with a compiled DLP config without starting the gateway.
pub fn simulate_config(
    config: &DlpConfig,
    policy: &str,
    direction: &str,
    text: &str,
) -> anyhow::Result<Value> {
    let engine = DlpEngine::compile(config).map_err(anyhow::Error::msg)?;
    let direction_enum = match direction {
        "input" => DlpDirection::Input,
        "output" => DlpDirection::Output,
        other => anyhow::bail!("unknown DLP direction '{other}' (expected input or output)"),
    };
    let mut sanitized = text.to_string();
    let outcome = engine
        .inspect_text_for(
            policy,
            direction_enum,
            miser_types::DlpDestination::AdminSimulate,
            "content",
            &mut sanitized,
        )
        .map_err(|error| anyhow::anyhow!(error))?;
    let findings: Vec<Value> = outcome
        .findings
        .iter()
        .map(|finding| {
            json!({
                "rule": finding.rule,
                "severity": finding.severity.as_str(),
                "field": finding.field,
                "count": finding.count,
                "spans": finding
                    .spans
                    .iter()
                    .map(|span| json!({"start": span.start, "len": span.len}))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    let preview = if outcome.is_blocked() {
        Value::Null
    } else {
        Value::String(sanitized)
    };
    Ok(json!({
        "policy": policy,
        "direction": direction,
        "mode": engine.policy_mode(policy).as_str(),
        "action": outcome.action.as_str(),
        "changed": outcome.changed,
        "findings": findings,
        "text": preview,
    }))
}

/// Evaluate a JSONL corpus of `{"detector","text","expected"}` cases by running
/// each detector in isolation through the real DLP engine.
pub fn evaluate_corpus(corpus: &str) -> anyhow::Result<Value> {
    use std::collections::{BTreeMap, HashMap};

    let mut engines: HashMap<String, DlpEngine> = HashMap::new();
    let mut counts: BTreeMap<String, [u64; 4]> = BTreeMap::new();
    let mut cases = 0u64;
    for (line_number, line) in corpus.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let case: Value = serde_json::from_str(line)
            .map_err(|error| anyhow::anyhow!("corpus line {}: {error}", line_number + 1))?;
        let detector = case
            .get("detector")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("corpus line {}: missing detector", line_number + 1))?;
        let text = case
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("corpus line {}: missing text", line_number + 1))?;
        let expected = case
            .get("expected")
            .and_then(Value::as_bool)
            .ok_or_else(|| anyhow::anyhow!("corpus line {}: missing expected", line_number + 1))?;

        if !engines.contains_key(detector) {
            let config: DlpConfig = serde_json::from_value(json!({
                "mode": "enforce",
                "default_policy": "eval",
                "max_scan_bytes": 1_048_576,
                "policies": {
                    "eval": {
                        "direction": "input",
                        "on_match": "redact",
                        "rules": {detector: {"action": "redact", "severity": "high"}}
                    }
                }
            }))
            .map_err(anyhow::Error::msg)?;
            let engine = DlpEngine::compile(&config).map_err(anyhow::Error::msg)?;
            engines.insert(detector.to_string(), engine);
        }
        let mut body = json!({"messages": [{"role": "user", "content": text}]});
        let outcome = engines
            .get(detector)
            .expect("engine cached")
            .inspect_request("eval", &mut body)
            .map_err(|error| anyhow::anyhow!(error))?;
        let predicted = outcome
            .findings
            .iter()
            .any(|finding| finding.rule == detector);
        let entry = counts.entry(detector.to_string()).or_insert([0; 4]);
        match (predicted, expected) {
            (true, true) => entry[0] += 1,
            (true, false) => entry[1] += 1,
            (false, true) => entry[2] += 1,
            (false, false) => entry[3] += 1,
        }
        cases += 1;
    }
    anyhow::ensure!(cases > 0, "DLP corpus contains no cases");
    let mut detectors = serde_json::Map::new();
    let mut min_precision = 1.0f64;
    let mut min_recall = 1.0f64;
    for (detector, [tp, fp, fn_, tn]) in counts {
        let precision = if tp + fp == 0 {
            1.0
        } else {
            tp as f64 / (tp + fp) as f64
        };
        let recall = if tp + fn_ == 0 {
            1.0
        } else {
            tp as f64 / (tp + fn_) as f64
        };
        min_precision = min_precision.min(precision);
        min_recall = min_recall.min(recall);
        detectors.insert(
            detector,
            json!({
                "tp": tp,
                "fp": fp,
                "fn": fn_,
                "tn": tn,
                "precision": precision,
                "recall": recall,
            }),
        );
    }
    Ok(json!({
        "cases": cases,
        "min_precision": min_precision,
        "min_recall": min_recall,
        "detectors": detectors,
    }))
}

pub fn run_eval(path: &str) -> anyhow::Result<()> {
    let corpus = std::fs::read_to_string(path)?;
    let result = evaluate_corpus(&corpus)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

pub fn run(
    config_path: &str,
    policy: &str,
    direction: &str,
    mode_override: Option<&str>,
    text: &str,
) -> anyhow::Result<()> {
    let raw = std::fs::read_to_string(config_path)?;
    let mut gateway: GatewayConfig = toml::from_str(&raw).map_err(|error| {
        anyhow::anyhow!("invalid gateway config {config_path}: {}", error.message())
    })?;
    if let Some(mode) = mode_override {
        let mode = match mode {
            "off" => miser_types::DlpMode::Off,
            "monitor" => miser_types::DlpMode::Monitor,
            "enforce" => miser_types::DlpMode::Enforce,
            other => anyhow::bail!("unknown DLP mode '{other}' (expected off, monitor, enforce)"),
        };
        let selected = gateway
            .dlp
            .policies
            .get_mut(policy)
            .ok_or_else(|| anyhow::anyhow!("unknown DLP policy '{policy}'"))?;
        selected.mode = Some(mode);
    }
    let result = simulate_config(&gateway.dlp, policy, direction, text)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> DlpConfig {
        serde_json::from_value(json!({
            "mode": "enforce",
            "default_policy": "standard",
            "policies": {
                "standard": {
                    "direction": "both",
                    "on_match": "redact",
                    "rules": {
                        "email": {"action": "redact", "severity": "medium"},
                        "ssn": {"action": "block", "severity": "critical"}
                    }
                }
            }
        }))
        .expect("config parses")
    }

    #[test]
    fn empty_detector_corpus_cannot_report_perfect_metrics() {
        assert!(evaluate_corpus("\n# no cases\n").is_err());
    }

    #[test]
    fn labelled_detector_corpus_meets_precision_and_recall() {
        let result = evaluate_corpus(include_str!("../../../evals/dlp_cases.jsonl"))
            .expect("corpus evaluates");
        assert!(result["cases"].as_u64().unwrap() >= 30);
        assert_eq!(result["min_precision"], 1.0, "{result}");
        assert_eq!(result["min_recall"], 1.0, "{result}");
        assert_eq!(result["detectors"].as_object().unwrap().len(), 15);
    }

    #[test]
    fn simulator_redacts_and_never_echoes_blocked_text() {
        let redacted = simulate_config(&config(), "standard", "input", "mail alice@example.com")
            .expect("simulate");
        assert_eq!(redacted["action"], "redact");
        assert_eq!(redacted["findings"][0]["rule"], "email");
        assert_eq!(redacted["text"], "mail [REDACTED:email]");

        let blocked =
            simulate_config(&config(), "standard", "input", "ssn 123-45-6789").expect("simulate");
        assert_eq!(blocked["action"], "block");
        assert!(blocked["text"].is_null());
    }

    #[test]
    fn simulator_rejects_unknown_direction() {
        let error = simulate_config(&config(), "standard", "sideways", "text")
            .expect_err("unknown direction");
        assert!(error.to_string().contains("unknown DLP direction"));
    }
}
