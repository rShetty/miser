//! Inline data-loss-prevention engine.
//!
//! Pure, synchronous, no I/O: compiled policy rules scan the content-bearing
//! fields of chat-completion requests and responses and return an action the
//! gateway applies. Patterns mirror the Sentiel DLP defaults so both services
//! use the same detector vocabulary.

use std::collections::HashMap;
use std::fmt;

use miser_types::{
    DlpAction, DlpConfig, DlpDirection, DlpMode, DlpPolicyConfig, DlpRuleConfig, DlpSeverity,
};
use regex::Regex;
use serde_json::Value;

pub mod stream;

/// Built-in detectors, kept in lockstep with Sentiel's `load_default_patterns`.
const BUILTIN_PATTERNS: &[(&str, &str)] = &[
    ("email", r"[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}"),
    ("ssn", r"\b\d{3}-\d{2}-\d{4}\b"),
    ("credit_card", r"\b(?:\d[ -]*?){13,16}\b"),
    ("phone", r"\b\d{3}[-.]?\d{3}[-.]?\d{4}\b"),
    (
        "api_key",
        r#"(?i)(?:api[_-]?key|apikey|token|secret|password)\s*[:=]\s*['"]?[a-zA-Z0-9_\-]{20,}['"]?"#,
    ),
    ("aws_key", r"AKIA[0-9A-Z]{16}"),
    ("github_token", r"gh[pousr]_[A-Za-z0-9]{36,}"),
    ("slack_token", r"xox[baprs]-[A-Za-z0-9-]{10,}"),
    (
        "private_key",
        r"-----BEGIN (?:RSA |EC |DSA |OPENSSH )?PRIVATE KEY-----",
    ),
    (
        "jwt",
        r"eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DlpError {
    UnknownPolicy(String),
    TooLarge,
    MalformedStream,
}

impl fmt::Display for DlpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DlpError::UnknownPolicy(name) => write!(f, "unknown DLP policy '{name}'"),
            DlpError::TooLarge => write!(f, "content exceeds the DLP scan limit"),
            DlpError::MalformedStream => {
                write!(f, "streaming response could not be scanned by DLP")
            }
        }
    }
}

impl std::error::Error for DlpError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: String,
    pub severity: DlpSeverity,
    pub field: String,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outcome {
    pub action: DlpAction,
    pub findings: Vec<Finding>,
    pub changed: bool,
}

impl Outcome {
    pub fn is_blocked(&self) -> bool {
        self.action == DlpAction::Block
    }

    pub fn is_redacted(&self) -> bool {
        self.changed
    }

    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }
}

struct CompiledRule {
    name: String,
    action: DlpAction,
    severity: DlpSeverity,
    regex: Regex,
    validate_luhn: bool,
}

struct CompiledPolicy {
    direction: DlpDirection,
    rules: Vec<CompiledRule>,
}

pub struct DlpEngine {
    mode: DlpMode,
    default_policy: String,
    max_scan_bytes: usize,
    policies: HashMap<String, CompiledPolicy>,
}

fn action_rank(action: DlpAction) -> u8 {
    match action {
        DlpAction::Allow => 0,
        DlpAction::Tag => 1,
        DlpAction::Redact => 2,
        DlpAction::Block => 3,
    }
}

fn builtin_pattern(name: &str) -> Option<&'static str> {
    BUILTIN_PATTERNS
        .iter()
        .find(|(detector, _)| *detector == name)
        .map(|(_, pattern)| *pattern)
}

fn compile_rule(
    name: &str,
    rule: &DlpRuleConfig,
    on_match: DlpAction,
) -> Result<CompiledRule, String> {
    let pattern = match rule.pattern.as_deref() {
        Some(pattern) => pattern.to_string(),
        None => builtin_pattern(name)
            .ok_or_else(|| {
                format!("DLP rule '{name}' has no pattern and is not a built-in detector")
            })?
            .to_string(),
    };
    let regex = Regex::new(&pattern)
        .map_err(|error| format!("DLP rule '{name}' has an invalid pattern: {error}"))?;
    let validate = rule.validate.as_deref().map(|v| v.to_ascii_lowercase());
    if let Some(validate) = &validate {
        if validate != "luhn" {
            return Err(format!(
                "DLP rule '{name}' has unknown validator '{validate}'"
            ));
        }
    }
    let validate_luhn =
        validate.as_deref() == Some("luhn") || (rule.pattern.is_none() && name == "credit_card");
    Ok(CompiledRule {
        name: name.to_string(),
        action: rule.action.unwrap_or(on_match),
        severity: rule.severity,
        regex,
        validate_luhn,
    })
}

fn compile_policy(policy: &DlpPolicyConfig) -> Result<CompiledPolicy, String> {
    let mut rules = Vec::with_capacity(policy.rules.len());
    for (name, rule) in &policy.rules {
        rules.push(compile_rule(name, rule, policy.on_match)?);
    }
    Ok(CompiledPolicy {
        direction: policy.direction,
        rules,
    })
}

impl DlpEngine {
    pub fn compile(config: &DlpConfig) -> Result<Self, String> {
        let mut policies = HashMap::with_capacity(config.policies.len());
        for (name, policy) in &config.policies {
            policies.insert(name.clone(), compile_policy(policy)?);
        }
        if config.mode != DlpMode::Off && !policies.contains_key(&config.default_policy) {
            return Err(format!(
                "DLP default_policy '{}' is not defined",
                config.default_policy
            ));
        }
        if config.max_scan_bytes == 0 {
            return Err("DLP max_scan_bytes must be greater than 0".to_string());
        }
        Ok(Self {
            mode: config.mode,
            default_policy: config.default_policy.clone(),
            max_scan_bytes: config.max_scan_bytes,
            policies,
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.mode != DlpMode::Off
    }

    pub fn mode(&self) -> DlpMode {
        self.mode
    }

    pub fn default_policy(&self) -> &str {
        &self.default_policy
    }

    pub fn max_scan_bytes(&self) -> usize {
        self.max_scan_bytes
    }

    pub fn policy_exists(&self, name: &str) -> bool {
        self.policies.contains_key(name)
    }

    pub fn has_output_rules(&self, policy: &str) -> bool {
        match self.policies.get(policy) {
            Some(policy) => {
                (policy.direction == DlpDirection::Output || policy.direction == DlpDirection::Both)
                    && !policy.rules.is_empty()
            }
            None => false,
        }
    }

    pub fn inspect_request(&self, policy: &str, body: &mut Value) -> Result<Outcome, DlpError> {
        self.inspect(policy, body, DlpDirection::Input)
    }

    pub fn inspect_response(&self, policy: &str, body: &mut Value) -> Result<Outcome, DlpError> {
        self.inspect(policy, body, DlpDirection::Output)
    }

    /// Scan one free-form text field. Used by the SSE streaming scanner,
    /// which reassembles delta content across chunks before applying the
    /// same policy rules as the non-streaming body walker.
    pub fn inspect_text(
        &self,
        policy_name: &str,
        direction: DlpDirection,
        field: &str,
        text: &mut String,
    ) -> Result<Outcome, DlpError> {
        if self.mode == DlpMode::Off {
            return Ok(Outcome::default());
        }
        let policy = self
            .policies
            .get(policy_name)
            .ok_or_else(|| DlpError::UnknownPolicy(policy_name.to_string()))?;
        let applies = policy.direction == DlpDirection::Both || policy.direction == direction;
        if !applies || policy.rules.is_empty() {
            return Ok(Outcome::default());
        }
        let mut findings = Vec::new();
        let mut overall = DlpAction::Allow;
        let mut changed = false;
        let mut scanned = 0usize;
        self.process_field(
            policy,
            field,
            text,
            &mut findings,
            &mut overall,
            &mut changed,
            &mut scanned,
        )?;
        Ok(Outcome {
            action: overall,
            findings,
            changed,
        })
    }

    fn inspect(
        &self,
        policy_name: &str,
        body: &mut Value,
        direction: DlpDirection,
    ) -> Result<Outcome, DlpError> {
        if self.mode == DlpMode::Off {
            return Ok(Outcome::default());
        }
        let policy = self
            .policies
            .get(policy_name)
            .ok_or_else(|| DlpError::UnknownPolicy(policy_name.to_string()))?;
        let applies = policy.direction == DlpDirection::Both || policy.direction == direction;
        if !applies || policy.rules.is_empty() {
            return Ok(Outcome::default());
        }

        let mut findings = Vec::new();
        let mut overall = DlpAction::Allow;
        let mut changed = false;
        let mut scanned = 0usize;
        let mut error: Option<DlpError> = None;

        {
            let mut visit = |field: &str, text: &mut String| {
                if error.is_some() {
                    return;
                }
                let result = self.process_field(
                    policy,
                    field,
                    text,
                    &mut findings,
                    &mut overall,
                    &mut changed,
                    &mut scanned,
                );
                if let Err(err) = result {
                    error = Some(err);
                }
            };
            match direction {
                DlpDirection::Input => visit_request_fields(body, &mut visit),
                DlpDirection::Output => visit_response_fields(body, &mut visit),
                DlpDirection::Both => {}
            }
        }

        if let Some(err) = error {
            return Err(err);
        }

        Ok(Outcome {
            action: overall,
            findings,
            changed,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn process_field(
        &self,
        policy: &CompiledPolicy,
        field: &str,
        text: &mut String,
        findings: &mut Vec<Finding>,
        overall: &mut DlpAction,
        changed: &mut bool,
        scanned: &mut usize,
    ) -> Result<(), DlpError> {
        if text.is_empty() {
            return Ok(());
        }
        *scanned = scanned.saturating_add(text.len());
        if *scanned > self.max_scan_bytes {
            return Err(DlpError::TooLarge);
        }

        struct Hit {
            start: usize,
            end: usize,
            rule: usize,
        }

        let mut hits: Vec<Hit> = Vec::new();
        for (index, rule) in policy.rules.iter().enumerate() {
            let mut count = 0usize;
            for matched in rule.regex.find_iter(text) {
                if rule.validate_luhn && !luhn_valid(matched.as_str()) {
                    continue;
                }
                hits.push(Hit {
                    start: matched.start(),
                    end: matched.end(),
                    rule: index,
                });
                count += 1;
            }
            if count > 0 {
                findings.push(Finding {
                    rule: rule.name.clone(),
                    severity: rule.severity,
                    field: field.to_string(),
                    count,
                });
                let action = if self.mode == DlpMode::Monitor {
                    DlpAction::Tag
                } else {
                    rule.action
                };
                if action_rank(action) > action_rank(*overall) {
                    *overall = action;
                }
            }
        }

        if self.mode == DlpMode::Enforce && *overall == DlpAction::Redact {
            let mut spans: Vec<(usize, usize, usize)> = hits
                .iter()
                .filter(|hit| policy.rules[hit.rule].action == DlpAction::Redact)
                .map(|hit| (hit.start, hit.end, hit.rule))
                .collect();
            spans.sort_by(|left, right| left.0.cmp(&right.0).then(right.1.cmp(&left.1)));
            let mut cursor = 0usize;
            let mut out = String::with_capacity(text.len());
            for (start, end, rule_index) in spans {
                if start < cursor || start > text.len() || end > text.len() {
                    continue;
                }
                out.push_str(&text[cursor..start]);
                out.push_str("[REDACTED:");
                out.push_str(&policy.rules[rule_index].name);
                out.push(']');
                cursor = end;
            }
            out.push_str(&text[cursor..]);
            if out != *text {
                *text = out;
                *changed = true;
            }
        }

        Ok(())
    }
}

fn luhn_valid(value: &str) -> bool {
    let digits: Vec<u32> = value.chars().filter_map(|c| c.to_digit(10)).collect();
    if digits.len() < 13 || digits.len() > 19 {
        return false;
    }
    let mut sum = 0u32;
    let mut double = false;
    for digit in digits.iter().rev() {
        let mut value = *digit;
        if double {
            value *= 2;
            if value > 9 {
                value -= 9;
            }
        }
        sum += value;
        double = !double;
    }
    sum % 10 == 0
}

fn visit_request_fields(body: &mut Value, visit: &mut dyn FnMut(&str, &mut String)) {
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for (index, message) in messages.iter_mut().enumerate() {
            if let Some(content) = message.get_mut("content") {
                match content {
                    Value::String(text) => {
                        visit(&format!("messages[{index}].content"), text);
                    }
                    Value::Array(parts) => {
                        for (part_index, part) in parts.iter_mut().enumerate() {
                            let is_text = part
                                .get("type")
                                .and_then(Value::as_str)
                                .is_some_and(|kind| kind == "text");
                            if !is_text {
                                continue;
                            }
                            if let Some(Value::String(text)) = part.get_mut("text") {
                                visit(
                                    &format!("messages[{index}].content[{part_index}].text"),
                                    text,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for (call_index, call) in calls.iter_mut().enumerate() {
                    if let Some(Value::String(arguments)) = call.pointer_mut("/function/arguments")
                    {
                        visit(
                            &format!(
                                "messages[{index}].tool_calls[{call_index}].function.arguments"
                            ),
                            arguments,
                        );
                    }
                }
            }
        }
    }

    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for (index, tool) in tools.iter_mut().enumerate() {
            if let Some(Value::String(text)) = tool.pointer_mut("/function/description") {
                visit(&format!("tools[{index}].function.description"), text);
            }
            if let Some(parameters) = tool.pointer_mut("/function/parameters") {
                walk_strings(
                    parameters,
                    &format!("tools[{index}].function.parameters"),
                    visit,
                );
            }
        }
    }
}

fn visit_response_fields(body: &mut Value, visit: &mut dyn FnMut(&str, &mut String)) {
    if let Some(choices) = body.get_mut("choices").and_then(Value::as_array_mut) {
        for (index, choice) in choices.iter_mut().enumerate() {
            if let Some(message) = choice.get_mut("message") {
                if let Some(Value::String(text)) = message.get_mut("content") {
                    visit(&format!("choices[{index}].message.content"), text);
                }
                if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                    for (call_index, call) in calls.iter_mut().enumerate() {
                        if let Some(Value::String(arguments)) =
                            call.pointer_mut("/function/arguments")
                        {
                            visit(
                                &format!(
                                    "choices[{index}].message.tool_calls[{call_index}].function.arguments"
                                ),
                                arguments,
                            );
                        }
                    }
                }
            }
            if let Some(Value::String(text)) = choice.get_mut("text") {
                visit(&format!("choices[{index}].text"), text);
            }
        }
    }
}

fn walk_strings(value: &mut Value, path: &str, visit: &mut dyn FnMut(&str, &mut String)) {
    match value {
        Value::String(text) => visit(path, text),
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                walk_strings(item, &format!("{path}[{index}]"), visit);
            }
        }
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                walk_strings(item, &format!("{path}.{key}"), visit);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn engine(mode: DlpMode, config: DlpConfig) -> DlpEngine {
        let mut config = config;
        config.mode = mode;
        DlpEngine::compile(&config).expect("engine compiles")
    }

    fn policy(direction: DlpDirection, rules: Value) -> DlpConfig {
        let policies: HashMap<String, DlpPolicyConfig> = serde_json::from_value(
            json!({"standard": {"direction": direction, "on_match": "redact", "rules": rules}}),
        )
        .expect("policies parse");
        DlpConfig {
            mode: DlpMode::Enforce,
            default_policy: "standard".into(),
            max_scan_bytes: 1_048_576,
            policies: policies.into_iter().collect(),
            sentiel: Default::default(),
        }
    }

    #[test]
    fn detects_and_redacts_email_in_input() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"email": {"action": "redact", "severity": "medium"}}),
            ),
        );
        let mut body = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "mail ada@example.com now"}]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert_eq!(outcome.action, DlpAction::Redact);
        assert!(outcome.changed);
        assert_eq!(body["messages"][0]["content"], "mail [REDACTED:email] now");
    }

    #[test]
    fn monitor_mode_detects_without_mutating() {
        let engine = engine(
            DlpMode::Monitor,
            policy(
                DlpDirection::Input,
                json!({"ssn": {"action": "block", "severity": "critical"}}),
            ),
        );
        let mut body = json!({
            "messages": [{"role": "user", "content": "my ssn is 123-45-6789"}]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert_eq!(outcome.action, DlpAction::Tag);
        assert!(!outcome.changed);
        assert_eq!(body["messages"][0]["content"], "my ssn is 123-45-6789");
    }

    #[test]
    fn luhn_validation_filters_false_credit_card_matches() {
        assert!(luhn_valid("4111 1111 1111 1111"));
        assert!(!luhn_valid("1234 5678 9012 3456"));
    }

    #[test]
    fn max_scan_bytes_is_fail_closed() {
        let mut config = policy(DlpDirection::Input, json!({"email": {"action": "redact"}}));
        config.max_scan_bytes = 4;
        let engine = DlpEngine::compile(&config).unwrap();
        let mut body = json!({"messages": [{"role": "user", "content": "a@b.co"}]});
        assert_eq!(
            engine.inspect_request("standard", &mut body),
            Err(DlpError::TooLarge)
        );
    }

    #[test]
    fn unknown_policy_is_an_error() {
        let engine = engine(
            DlpMode::Enforce,
            policy(DlpDirection::Input, json!({"email": {"action": "redact"}})),
        );
        let mut body = json!({});
        assert_eq!(
            engine.inspect_request("missing", &mut body),
            Err(DlpError::UnknownPolicy("missing".into()))
        );
    }
}
