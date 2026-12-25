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
        .inspect_text(policy, direction_enum, "content", &mut sanitized)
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
        "mode": engine.mode().as_str(),
        "action": outcome.action.as_str(),
        "changed": outcome.changed,
        "findings": findings,
        "text": preview,
    }))
}

pub fn run(
    config_path: &str,
    policy: &str,
    direction: &str,
    mode_override: Option<&str>,
    text: &str,
) -> anyhow::Result<()> {
    let raw = std::fs::read_to_string(config_path)?;
    let mut gateway: GatewayConfig = toml::from_str(&raw)?;
    if let Some(mode) = mode_override {
        gateway.dlp.mode = match mode {
            "off" => miser_types::DlpMode::Off,
            "monitor" => miser_types::DlpMode::Monitor,
            "enforce" => miser_types::DlpMode::Enforce,
            other => anyhow::bail!("unknown DLP mode '{other}' (expected off, monitor, enforce)"),
        };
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
