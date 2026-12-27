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

fn detector_engine(detector: &str, rule: Value) -> anyhow::Result<DlpEngine> {
    let config: DlpConfig = serde_json::from_value(json!({
        "mode": "enforce",
        "default_policy": "eval",
        "max_scan_bytes": 1_048_576,
        "policies": {
            "eval": {
                "direction": "input",
                "on_match": "redact",
                "rules": {detector: rule}
            }
        }
    }))?;
    DlpEngine::compile(&config).map_err(anyhow::Error::msg)
}

#[derive(Default)]
struct Counts {
    tp: u64,
    fp: u64,
    misses: u64,
    tn: u64,
}

impl Counts {
    fn record(&mut self, predicted: bool, expected: bool) {
        *match (predicted, expected) {
            (true, true) => &mut self.tp,
            (true, false) => &mut self.fp,
            (false, true) => &mut self.misses,
            (false, false) => &mut self.tn,
        } += 1;
    }

    fn precision(&self) -> f64 {
        if self.tp + self.fp == 0 {
            1.0
        } else {
            self.tp as f64 / (self.tp + self.fp) as f64
        }
    }

    fn recall(&self) -> f64 {
        if self.tp + self.misses == 0 {
            1.0
        } else {
            self.tp as f64 / (self.tp + self.misses) as f64
        }
    }

    fn metrics(&self) -> Value {
        json!({
            "tp": self.tp,
            "fp": self.fp,
            "fn": self.misses,
            "tn": self.tn,
            "precision": self.precision(),
            "recall": self.recall(),
        })
    }
}

/// Evaluate a JSONL corpus of `{"detector","text","expected"}` cases by running
/// each detector in isolation through the real DLP engine.
pub fn evaluate_corpus(corpus: &str) -> anyhow::Result<Value> {
    use std::collections::{BTreeMap, HashMap};

    let mut engines: HashMap<String, DlpEngine> = HashMap::new();
    let mut counts: BTreeMap<String, Counts> = BTreeMap::new();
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
            engines.insert(detector.to_string(), detector_engine(detector, json!({}))?);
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
        counts
            .entry(detector.to_string())
            .or_default()
            .record(predicted, expected);
        cases += 1;
    }
    anyhow::ensure!(cases > 0, "DLP corpus contains no cases");
    let mut detectors = serde_json::Map::new();
    let mut min_precision = 1.0f64;
    let mut min_recall = 1.0f64;
    for (detector, counts) in counts {
        min_precision = min_precision.min(counts.precision());
        min_recall = min_recall.min(counts.recall());
        detectors.insert(detector, counts.metrics());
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

/// Evaluate the Obscura India JSONL format at document level. A positive has
/// an AADHAAR annotation; a prediction requires enforcement, not just a tag.
fn evaluate_aadhaar_heldout(corpus: &str) -> anyhow::Result<Value> {
    #[derive(serde::Deserialize)]
    struct Annotation {
        #[serde(rename = "type")]
        kind: String,
    }

    #[derive(serde::Deserialize)]
    struct Document {
        text: String,
        entities: Vec<Annotation>,
    }

    let policies = [
        ("default", json!({})),
        ("nearby_label", json!({"aadhaar_context_threshold": 1})),
        ("checksum_only", json!({"validate": "verhoeff"})),
    ];
    let mut engines = policies
        .into_iter()
        .map(|(name, rule)| {
            Ok((
                name,
                detector_engine("aadhaar_india", rule)?,
                Counts::default(),
            ))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut cases = 0;
    let mut positives = 0;
    for (index, line) in corpus.lines().enumerate() {
        let Document { text, entities } = serde_json::from_str(line)
            .map_err(|_| anyhow::anyhow!("invalid Obscura India JSONL at line {}", index + 1))?;
        let expected = entities.iter().any(|entity| entity.kind == "AADHAAR");
        cases += 1;
        positives += usize::from(expected);
        for (_, engine, counts) in &mut engines {
            let mut body = json!({"messages": [{"role": "user", "content": text}]});
            let outcome = engine
                .inspect_request("eval", &mut body)
                .map_err(|_| anyhow::anyhow!("Aadhaar inspection failed at line {}", index + 1))?;
            counts.record(outcome.is_redacted(), expected);
        }
    }
    anyhow::ensure!(
        positives > 0 && positives < cases,
        "Aadhaar held-out corpus needs positive and negative documents"
    );
    let policies: serde_json::Map<String, Value> = engines
        .into_iter()
        .map(|(name, _, counts)| (name.to_string(), counts.metrics()))
        .collect();
    Ok(json!({"cases": cases, "policies": policies}))
}

pub fn run_aadhaar_heldout(path: &str) -> anyhow::Result<()> {
    let corpus = std::fs::read_to_string(path)?;
    let result = evaluate_aadhaar_heldout(&corpus)?;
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
    fn aadhaar_heldout_compares_enforcement_policies_without_emitting_text() {
        let value = ["2341", "2341", "2346"].concat();
        let labelled = json!({"text": format!("UID: {value}"), "entities": [{"type": "AADHAAR"}]});
        let decoy = json!({"text": format!("UTR: {value}"), "entities": []});
        let report = evaluate_aadhaar_heldout(&format!("{labelled}\n{decoy}\n")).unwrap();
        let policies = &report["policies"];
        assert_eq!(policies["default"]["tp"], 1);
        assert_eq!(policies["default"]["fp"], 0);
        assert_eq!(policies["checksum_only"]["precision"], 0.5);
        assert!(!report.to_string().contains(&value));
        assert!(evaluate_aadhaar_heldout(&labelled.to_string()).is_err());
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
