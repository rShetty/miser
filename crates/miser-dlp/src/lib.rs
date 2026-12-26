//! Inline data-loss-prevention engine.
//!
//! Pure, synchronous, no I/O: compiled policy rules scan the content-bearing
//! fields of chat-completion requests and responses and return an action the
//! gateway applies. Patterns mirror the Sentiel DLP defaults so both services
//! use the same detector vocabulary.

use std::collections::HashMap;
use std::fmt;
use std::sync::LazyLock;

use miser_types::{
    DlpAction, DlpConfig, DlpDirection, DlpMode, DlpPolicyConfig, DlpRuleConfig, DlpSeverity,
};
use regex::{Regex, RegexSet};
use serde_json::Value;

pub mod stream;

/// Built-in detectors, kept in lockstep with Sentiel's `load_default_patterns`.
/// `entropy_secret` is a Miser extension: a generic high-entropy secret
/// candidate filtered by [`entropy_valid`], for credentials that do not carry
/// a label such as `api_key=`.
const BUILTIN_PATTERNS: &[(&str, &str)] = &[
    ("email", r"[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}"),
    ("ssn", r"\b\d{3}-\d{2}-\d{4}\b"),
    ("credit_card", r"\b(?:\d[ -]*?){13,16}\b"),
    (
        "phone",
        r"(?:\+?1[-. ]?)?(?:\(\d{3}\)[ .-]?|\d{3}[-. ])\d{3}[-. ]\d{4}\b",
    ),
    (
        "api_key",
        r#"(?i)(?:api[_-]?key|apikey|token|secret|password)\s*[:=]\s*['"]?[a-zA-Z0-9_\-]{20,}['"]?"#,
    ),
    ("aws_key", r"AKIA[0-9A-Z]{16}"),
    ("github_token", r"gh[pousr]_[A-Za-z0-9]{36,}"),
    ("slack_token", r"xox[baprs]-[A-Za-z0-9-]{10,}"),
    (
        "private_key",
        r"(?s)-----BEGIN (?:RSA |EC |DSA |OPENSSH )?PRIVATE KEY-----.*?-----END (?:RSA |EC |DSA |OPENSSH )?PRIVATE KEY-----",
    ),
    (
        "jwt",
        r"eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
    ),
    ("entropy_secret", r"[A-Za-z0-9+/=_-]{32,}"),
    ("pan_india", r"\b[A-Z]{5}[0-9]{4}[A-Z]\b"),
    ("aadhaar_india", r"\b[2-9]\d{3}(?:[ -]?\d{4}){2}\b"),
    ("ifsc_india", r"\b[A-Z]{4}0[A-Z0-9]{6}\b"),
    (
        "upi_india",
        r"(?i)\b[a-z0-9._-]{2,}@(?:okhdfcbank|okicici|okaxis|oksbi|ybl|paytm|upi|apl|ibl|axl|airtel|fbl|jio|waaxis|waicici|wahdfcbank|barodampay|kotak|postbank|idfcfirst|freecharge|mobikwik|sliceaxis|indus|unionbank|pnb|bob|canara|cnrb|uco|yesbank|dbs)\b",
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

/// Byte-level location of one match inside a scanned field. Intentionally
/// stores offsets/lengths only, never the matched text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MatchSpan {
    pub start: usize,
    pub len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: String,
    pub severity: DlpSeverity,
    pub field: String,
    pub count: usize,
    /// Populated only when `dlp.include_spans = true`.
    pub spans: Vec<MatchSpan>,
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
    validate_entropy: bool,
    validate_verhoeff: bool,
}

struct CompiledPolicy {
    direction: DlpDirection,
    rules: Vec<CompiledRule>,
    allowlist: Vec<Regex>,
    /// Single-pass prefilter over every rule regex. Clean fields avoid running
    /// each rule's find_iter; any match falls through to the exact per-rule
    /// scan (validators and allowlists are applied there).
    prefilter: RegexSet,
}

pub struct DlpEngine {
    mode: DlpMode,
    default_policy: String,
    max_scan_bytes: usize,
    include_spans: bool,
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
        if validate != "luhn" && validate != "entropy" && validate != "verhoeff" {
            return Err(format!(
                "DLP rule '{name}' has unknown validator '{validate}'"
            ));
        }
    }
    let validate_luhn =
        validate.as_deref() == Some("luhn") || (rule.pattern.is_none() && name == "credit_card");
    let validate_entropy = validate.as_deref() == Some("entropy")
        || (rule.pattern.is_none() && name == "entropy_secret");
    let validate_verhoeff = validate.as_deref() == Some("verhoeff")
        || (rule.pattern.is_none() && name == "aadhaar_india");
    Ok(CompiledRule {
        name: name.to_string(),
        action: rule.action.unwrap_or(on_match),
        severity: rule.severity,
        regex,
        validate_luhn,
        validate_entropy,
        validate_verhoeff,
    })
}

fn compile_policy(name: &str, policy: &DlpPolicyConfig) -> Result<CompiledPolicy, String> {
    let mut rules = Vec::with_capacity(policy.rules.len());
    for (rule_name, rule) in &policy.rules {
        rules.push(compile_rule(rule_name, rule, policy.on_match)?);
    }
    let mut allowlist = Vec::with_capacity(policy.allowlist.len());
    for pattern in &policy.allowlist {
        let regex = Regex::new(pattern).map_err(|error| {
            format!("DLP policy '{name}' has an invalid allowlist pattern: {error}")
        })?;
        allowlist.push(regex);
    }
    let prefilter = RegexSet::new(rules.iter().map(|rule| rule.regex.as_str()))
        .map_err(|error| format!("DLP policy '{name}' failed to compile its prefilter: {error}"))?;
    Ok(CompiledPolicy {
        direction: policy.direction,
        rules,
        allowlist,
        prefilter,
    })
}

impl DlpEngine {
    pub fn compile(config: &DlpConfig) -> Result<Self, String> {
        let mut policies = HashMap::with_capacity(config.policies.len());
        for (name, policy) in &config.policies {
            policies.insert(name.clone(), compile_policy(name, policy)?);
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
            include_spans: config.include_spans,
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
        let has_zero_width = text.chars().any(is_zero_width);
        let has_base64 = BASE64.is_match(text);
        if !policy.prefilter.is_match(text) && !has_zero_width && !has_base64 {
            return Ok(());
        }

        struct Hit {
            start: usize,
            end: usize,
            rule: usize,
        }

        let mut hits: Vec<Hit> = Vec::new();
        for (index, rule) in policy.rules.iter().enumerate() {
            for matched in rule.regex.find_iter(text) {
                if validated_match(rule, matched.as_str()) {
                    hits.push(Hit {
                        start: matched.start(),
                        end: matched.end(),
                        rule: index,
                    });
                }
            }
        }
        // Zero-width characters inserted inside a secret defeat a direct regex
        // match. Scan a stripped view and map matches back to original spans
        // so redaction also removes the zero-width bytes.
        if has_zero_width {
            if let Some((stripped, index_map)) = strip_zero_width(text) {
                for (index, rule) in policy.rules.iter().enumerate() {
                    for matched in rule.regex.find_iter(&stripped) {
                        let candidate = matched.as_str();
                        if !validated_match(rule, candidate)
                            || is_allowlisted(&policy.allowlist, candidate)
                        {
                            continue;
                        }
                        let start = index_map[matched.start()];
                        let end = index_map[matched.end() - 1] + 1;
                        if start < end {
                            hits.push(Hit {
                                start,
                                end,
                                rule: index,
                            });
                        }
                    }
                }
            }
        }
        // Base64-encoded payloads: decode each candidate token and scan the
        // decoded UTF-8 text; a match redacts the whole encoded token.
        if has_base64 {
            for token in BASE64.find_iter(text) {
                if let Some(decoded) = decode_base64(token.as_str()) {
                    if let Ok(decoded_text) = std::str::from_utf8(&decoded) {
                        for (index, rule) in policy.rules.iter().enumerate() {
                            if rule
                                .regex
                                .find_iter(decoded_text)
                                .any(|matched| validated_match(rule, matched.as_str()))
                            {
                                hits.push(Hit {
                                    start: token.start(),
                                    end: token.end(),
                                    rule: index,
                                });
                            }
                        }
                    }
                }
            }
        }
        // A secondary scan can rediscover an unchanged match. Count and
        // report each rule's original byte range only once.
        if has_zero_width || has_base64 {
            hits.sort_unstable_by_key(|hit| (hit.rule, hit.start, hit.end));
            hits.dedup_by_key(|hit| (hit.rule, hit.start, hit.end));
        }
        // Allowlisted matches are suppressed before counting, verdict and
        // redaction: an allowlist entry is a policy decision, not a tag.
        if !policy.allowlist.is_empty() {
            hits.retain(|hit| !is_allowlisted(&policy.allowlist, &text[hit.start..hit.end]));
        }

        let mut counts = vec![0usize; policy.rules.len()];
        for hit in &hits {
            counts[hit.rule] += 1;
        }
        // Decide redaction from this field's own matches only. The overall
        // outcome is merged across fields afterwards, so a block in one field
        // cannot suppress redaction of another field (and vice versa).
        let mut field_action = DlpAction::Allow;
        for (index, rule) in policy.rules.iter().enumerate() {
            let count = counts[index];
            if count > 0 {
                let spans = if self.include_spans {
                    hits.iter()
                        .filter(|hit| hit.rule == index)
                        .map(|hit| MatchSpan {
                            start: hit.start,
                            len: hit.end - hit.start,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                findings.push(Finding {
                    rule: rule.name.clone(),
                    severity: rule.severity,
                    field: field.to_string(),
                    count,
                    spans,
                });
                let action = if self.mode == DlpMode::Monitor {
                    DlpAction::Tag
                } else {
                    rule.action
                };
                if action_rank(action) > action_rank(field_action) {
                    field_action = action;
                }
            }
        }
        if action_rank(field_action) > action_rank(*overall) {
            *overall = field_action;
        }

        if self.mode == DlpMode::Enforce && field_action == DlpAction::Redact {
            let mut spans: Vec<(usize, usize, usize)> = hits
                .iter()
                .filter(|hit| policy.rules[hit.rule].action == DlpAction::Redact)
                .map(|hit| (hit.start, hit.end, hit.rule))
                .collect();
            spans.sort_by(|left, right| left.0.cmp(&right.0).then(right.1.cmp(&left.1)));
            // Overlapping redact matches must cover the union of every match;
            // skipping a span because an earlier span overlaps it would leave
            // the non-overlapping tail of the later secret in the output.
            let mut merged: Vec<(usize, usize, usize)> = Vec::with_capacity(spans.len());
            for (start, end, rule_index) in spans {
                if let Some(last) = merged.last_mut() {
                    if start < last.1 {
                        last.1 = last.1.max(end);
                        continue;
                    }
                }
                merged.push((start, end, rule_index));
            }
            let mut cursor = 0usize;
            let mut out = String::with_capacity(text.len());
            for (start, end, rule_index) in merged {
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

fn is_zero_width(character: char) -> bool {
    matches!(
        character,
        '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' | '\u{2060}'
    )
}

fn validated_match(rule: &CompiledRule, matched: &str) -> bool {
    if matched.is_empty() {
        return false;
    }
    if rule.validate_luhn && !luhn_valid(matched) {
        return false;
    }
    if rule.validate_entropy && !entropy_valid(matched) {
        return false;
    }
    if rule.validate_verhoeff && !verhoeff_valid(matched) {
        return false;
    }
    true
}

fn strip_zero_width(text: &str) -> Option<(String, Vec<usize>)> {
    let mut stripped = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len());
    let mut changed = false;
    for (index, character) in text.char_indices() {
        if is_zero_width(character) {
            changed = true;
            continue;
        }
        let mut buffer = [0u8; 4];
        let encoded = character.encode_utf8(&mut buffer);
        for offset in 0..encoded.len() {
            map.push(index + offset);
        }
        stripped.push(character);
    }
    if !changed {
        return None;
    }
    Some((stripped, map))
}

static BASE64: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/]{16,}={0,2}").expect("base64 regex"));

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    if trimmed.len() % 4 == 1 {
        return None;
    }
    let mut output = Vec::with_capacity(trimmed.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in trimmed.bytes() {
        let value = match byte {
            b'A'..=b'Z' => (byte - b'A') as u32,
            b'a'..=b'z' => (byte - b'a' + 26) as u32,
            b'0'..=b'9' => (byte - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(output)
}

fn is_allowlisted(allowlist: &[Regex], text: &str) -> bool {
    allowlist.iter().any(|regex| {
        regex
            .find(text)
            .is_some_and(|matched| matched.start() == 0 && matched.end() == text.len())
    })
}

/// Verhoeff checksum used by the built-in `aadhaar_india` detector. Accepts
/// spaced/hyphenated 12-digit candidates, rejects repeated-digit sequences,
/// and verifies the Verhoeff check digit.
fn verhoeff_valid(value: &str) -> bool {
    const D: [[u8; 10]; 10] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [1, 2, 3, 4, 0, 6, 7, 8, 9, 5],
        [2, 3, 4, 0, 1, 7, 8, 9, 5, 6],
        [3, 4, 0, 1, 2, 8, 9, 5, 6, 7],
        [4, 0, 1, 2, 3, 9, 5, 6, 7, 8],
        [5, 9, 8, 7, 6, 0, 4, 3, 2, 1],
        [6, 5, 9, 8, 7, 1, 0, 4, 3, 2],
        [7, 6, 5, 9, 8, 2, 1, 0, 4, 3],
        [8, 7, 6, 5, 9, 3, 2, 1, 0, 4],
        [9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
    ];
    const P: [[u8; 10]; 8] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [1, 5, 7, 6, 2, 8, 3, 0, 9, 4],
        [5, 8, 0, 3, 7, 9, 6, 1, 4, 2],
        [8, 9, 1, 6, 0, 4, 3, 5, 2, 7],
        [9, 4, 5, 3, 1, 2, 6, 8, 7, 0],
        [4, 2, 8, 6, 5, 7, 3, 9, 0, 1],
        [2, 7, 9, 3, 8, 0, 6, 4, 1, 5],
        [7, 0, 4, 6, 9, 1, 3, 2, 5, 8],
    ];
    let mut digits = Vec::with_capacity(12);
    for byte in value.bytes() {
        match byte {
            b' ' | b'-' => continue,
            b'0'..=b'9' => digits.push(byte - b'0'),
            _ => return false,
        }
    }
    if digits.len() != 12 || digits.iter().all(|digit| *digit == digits[0]) {
        return false;
    }
    let mut checksum = 0u8;
    for (position, digit) in digits.iter().rev().enumerate() {
        checksum = D[checksum as usize][P[position % 8][*digit as usize] as usize];
    }
    checksum == 0
}

/// Generic secret heuristic used by the built-in `entropy_secret` detector.
///
/// Candidate runs are already constrained by the rule regex (32+ chars from
/// base64/hex/url-safe alphabets). This filter rejects low-entropy prose,
/// repeated characters, UUID-shaped hex with separators, and numeric-only
/// identifiers while accepting random base64/hex credentials.
fn entropy_valid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 32 {
        return false;
    }
    let mut lower = false;
    let mut upper = false;
    let mut digit = false;
    let mut symbol = false;
    for &byte in bytes {
        if byte.is_ascii_lowercase() {
            lower = true;
        } else if byte.is_ascii_uppercase() {
            upper = true;
        } else if byte.is_ascii_digit() {
            digit = true;
        } else {
            symbol = true;
        }
    }
    let classes = [lower, upper, digit, symbol]
        .into_iter()
        .filter(|present| *present)
        .count();
    if !digit || classes < 2 {
        return false;
    }
    let mut counts = [0usize; 256];
    for &byte in bytes {
        counts[byte as usize] += 1;
    }
    let len = bytes.len() as f64;
    let entropy = counts
        .iter()
        .filter(|count| **count > 0)
        .map(|count| {
            let p = *count as f64 / len;
            -p * p.log2()
        })
        .sum::<f64>();
    let is_hex = bytes.iter().all(|byte| byte.is_ascii_hexdigit());
    if is_hex {
        entropy >= 3.5
    } else {
        classes >= 3 && entropy >= 4.0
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
                    _ => {
                        // Non-text content parts (image_url, input_audio, file)
                        // are deliberately excluded: they are binary/base64
                        // payloads where regex matching is noise and unbounded.
                        // See docs/DLP.md coverage boundaries.
                    }
                }
            }
            visit_message_arguments(message, &format!("messages[{index}]"), visit);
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
                for field in ["reasoning", "reasoning_content", "refusal"] {
                    if let Some(Value::String(text)) = message.get_mut(field) {
                        visit(&format!("choices[{index}].message.{field}"), text);
                    }
                }
                visit_message_arguments(message, &format!("choices[{index}].message"), visit);
            }
            if let Some(Value::String(text)) = choice.get_mut("text") {
                visit(&format!("choices[{index}].text"), text);
            }
        }
    }
}

fn visit_message_arguments(
    message: &mut Value,
    path: &str,
    visit: &mut dyn FnMut(&str, &mut String),
) {
    if let Some(arguments) = message.pointer_mut("/function_call/arguments") {
        visit_arguments(arguments, &format!("{path}.function_call.arguments"), visit);
    }
    if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            if let Some(arguments) = call.pointer_mut("/function/arguments") {
                visit_arguments(
                    arguments,
                    &format!("{path}.tool_calls[{index}].function.arguments"),
                    visit,
                );
            }
        }
    }
}

/// Visit tool arguments whether they are a JSON string (OpenAI canonical) or an
/// object/array (some clients and providers accept structured arguments).
fn visit_arguments(value: &mut Value, path: &str, visit: &mut dyn FnMut(&str, &mut String)) {
    match value {
        Value::String(text) => visit(path, text),
        other => walk_strings(other, path, visit),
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
            // A property name is payload, not metadata. Never export it in
            // a finding, even if it is unrelated to the matched value.
            let child_path = format!("{path}.*");
            for item in map.values_mut() {
                walk_strings(item, &child_path, visit);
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
            include_spans: false,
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
    fn overlapping_redact_spans_cover_the_union() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({
                    "email": {"action": "redact", "severity": "medium"},
                    "domain_tail": {
                        "action": "redact",
                        "severity": "medium",
                        "pattern": "com-tail"
                    }
                }),
            ),
        );
        let text = ["alice", "@", "example.com-tail"].concat();
        let mut body = json!({"messages": [{"role": "user", "content": text}]});
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert!(outcome.changed);
        let output = body["messages"][0]["content"].as_str().unwrap();
        assert_eq!(output, "[REDACTED:email]");
        assert!(!output.contains("-tail"), "overlap tail leaked: {output}");
    }

    #[test]
    fn allowlist_requires_a_full_match_not_a_substring() {
        let mut config = policy(DlpDirection::Input, json!({"email": {"action": "redact"}}));
        config
            .policies
            .get_mut("standard")
            .expect("standard policy")
            .allowlist = vec!["support@example\\.com".to_string()];
        let engine = DlpEngine::compile(&config).expect("engine compiles");
        let allowed = ["support", "@", "example.com"].concat();
        let other = ["notsupport", "@", "example.com"].concat();
        let mut allowed_body = json!({"messages": [{"role": "user", "content": allowed}]});
        let allowed_outcome = engine
            .inspect_request("standard", &mut allowed_body)
            .unwrap();
        assert!(allowed_outcome.is_clean());
        assert!(!allowed_outcome.changed);
        assert_eq!(allowed_body["messages"][0]["content"], allowed);

        let mut other_body = json!({"messages": [{"role": "user", "content": other}]});
        let other_outcome = engine.inspect_request("standard", &mut other_body).unwrap();
        assert!(other_outcome.changed);
        assert_eq!(other_body["messages"][0]["content"], "[REDACTED:email]");
    }

    #[test]
    fn zero_length_regex_matches_are_ignored() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"empty": {"action": "redact", "pattern": ""}}),
            ),
        );
        let mut body = json!({"messages": [{"role": "user", "content": "abc"}]});
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert!(outcome.is_clean());
        assert!(!outcome.changed);
        assert_eq!(body["messages"][0]["content"], "abc");
    }

    #[test]
    fn allowlist_suppresses_known_match_but_not_other_matches() {
        let config: DlpConfig = serde_json::from_value(json!({
            "mode": "enforce",
            "default_policy": "standard",
            "policies": {
                "standard": {
                    "direction": "input",
                    "on_match": "redact",
                    "allowlist": ["^support@example\\.com$"],
                    "rules": {"email": {"action": "redact", "severity": "medium"}}
                }
            }
        }))
        .expect("config parses");
        let engine = DlpEngine::compile(&config).expect("engine compiles");
        let mut body = json!({
            "messages": [{"role": "user", "content": "mail support@example.com and alice@example.com"}]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert_eq!(outcome.action, DlpAction::Redact);
        assert_eq!(outcome.findings.len(), 1);
        assert_eq!(outcome.findings[0].count, 1);
        assert_eq!(
            body["messages"][0]["content"],
            "mail support@example.com and [REDACTED:email]"
        );
    }

    #[test]
    fn normalized_allowlist_preserves_only_the_approved_full_match() {
        let mut config = policy(DlpDirection::Both, json!({"email": {"action": "redact"}}));
        config.policies.get_mut("standard").unwrap().allowlist = vec![r"orbit@2x\.png".into()];
        let engine = DlpEngine::compile(&config).unwrap();
        let asset = "orbit\u{2060}@2x.png";
        for direction in [DlpDirection::Input, DlpDirection::Output] {
            for (input, expected) in [
                (asset, asset),
                ("orbit@2x.png", "orbit@2x.png"),
                ("orbit\u{2060}@2x.png.example.test", "[REDACTED:email]"),
                ("desk\u{2060}@example.test", "[REDACTED:email]"),
            ] {
                let mut text = input.to_owned();
                let outcome = engine
                    .inspect_text("standard", direction, "content", &mut text)
                    .unwrap();
                assert_eq!(text, expected);
                assert_eq!(outcome.is_clean(), input == expected);
            }
        }
        config
            .policies
            .get_mut("standard")
            .unwrap()
            .allowlist
            .clear();
        let engine = DlpEngine::compile(&config).unwrap();
        let mut text = asset.to_owned();
        let outcome = engine
            .inspect_text("standard", DlpDirection::Input, "content", &mut text)
            .unwrap();
        assert_eq!(outcome.action, DlpAction::Redact);
        assert_eq!(text, "[REDACTED:email]");
    }

    #[test]
    fn invalid_allowlist_pattern_is_rejected() {
        let mut config = policy(DlpDirection::Input, json!({"email": {"action": "redact"}}));
        config
            .policies
            .get_mut("standard")
            .expect("standard policy")
            .allowlist = vec!["(".to_string()];
        let error = DlpEngine::compile(&config)
            .err()
            .expect("invalid allowlist");
        assert!(error.contains("allowlist"), "{error}");
    }

    #[test]
    fn entropy_validator_rejects_prose_and_accepts_random_credentials() {
        assert!(entropy_valid("Zx9Qm2Lp7Rt4Vw8Yb3Nc6Kf1Hj5Sd0Ga"));
        assert!(entropy_valid("9f86d081884c7d659a2feaa0c55ad015"));
        assert!(!entropy_valid("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(!entropy_valid("some_very_long_lowercase_identifier_name"));
        assert!(!entropy_valid(
            "this_is_a_long_function_name_that_is_not_secret"
        ));
    }

    #[test]
    fn entropy_secret_detector_redacts_high_entropy_token() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"entropy_secret": {"action": "redact", "severity": "high"}}),
            ),
        );
        let mut body = json!({
            "messages": [{"role": "user", "content": "key Zx9Qm2Lp7Rt4Vw8Yb3Nc6Kf1Hj5Sd0Ga"}]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert!(outcome.changed);
        assert_eq!(outcome.action, DlpAction::Redact);
        assert_eq!(
            body["messages"][0]["content"],
            "key [REDACTED:entropy_secret]"
        );
    }

    #[test]
    fn scans_reasoning_content_and_refusal_in_non_streaming_responses() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Output,
                json!({"email": {"action": "redact", "severity": "medium"}}),
            ),
        );
        let email = ["alice", "@", "example.com"].concat();
        let mut body = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "ok",
                    "reasoning_content": format!("thinking about {email}"),
                    "refusal": format!("cannot share {email}")
                }
            }]
        });
        let outcome = engine.inspect_response("standard", &mut body).unwrap();
        assert!(outcome.changed);
        assert_eq!(body["choices"][0]["message"]["content"], "ok");
        assert_eq!(
            body["choices"][0]["message"]["reasoning_content"],
            "thinking about [REDACTED:email]"
        );
        assert_eq!(
            body["choices"][0]["message"]["refusal"],
            "cannot share [REDACTED:email]"
        );
        assert!(
            outcome
                .findings
                .iter()
                .any(|finding| finding.field == "choices[0].message.reasoning_content")
        );
        assert!(
            outcome
                .findings
                .iter()
                .any(|finding| finding.field == "choices[0].message.refusal")
        );
    }

    #[test]
    fn scans_legacy_function_call_and_object_form_tool_arguments() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"email": {"action": "redact", "severity": "medium"}}),
            ),
        );
        let email = ["ada", "@", "example.com"].concat();
        let mut body = json!({
            "messages": [
                {
                    "role": "assistant",
                    "content": null,
                    "function_call": {
                        "name": "send",
                        "arguments": format!("{{\"email\":\"{email}\"}}")
                    }
                },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "index": 0,
                        "type": "function",
                        "function": {"name": "send", "arguments": {"email": email}}
                    }]
                }
            ]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert!(outcome.changed);
        assert_eq!(
            body["messages"][0]["function_call"]["arguments"],
            "{\"email\":\"[REDACTED:email]\"}"
        );
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["arguments"]["email"],
            "[REDACTED:email]"
        );
        assert!(
            outcome
                .findings
                .iter()
                .any(|finding| finding.field == "messages[0].function_call.arguments")
        );
        assert!(
            outcome.findings.iter().any(|finding| {
                finding.field == "messages[1].tool_calls[0].function.arguments.*"
            })
        );
    }

    #[test]
    fn output_tool_arguments_redact_values_without_reporting_property_names() {
        let engine = engine(
            DlpMode::Enforce,
            policy(DlpDirection::Output, json!({"email": {"action": "redact"}})),
        );
        let property = ["private-label", "@", "example.test"].concat();
        let value = ["recipient", "@", "example.test"].concat();
        let mut response = json!({"choices":[{"message":{
            "function_call": {"arguments": [value]},
            "tool_calls": [{"function": {"arguments": {(property.clone()): value}}}]
        }}]});
        let outcome = engine.inspect_response("standard", &mut response).unwrap();
        assert_eq!(
            response["choices"][0]["message"]["function_call"]["arguments"][0],
            "[REDACTED:email]"
        );
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"][&property],
            "[REDACTED:email]"
        );
        let fields: Vec<_> = outcome
            .findings
            .iter()
            .map(|finding| finding.field.as_str())
            .collect();
        assert_eq!(
            fields,
            [
                "choices[0].message.function_call.arguments[0]",
                "choices[0].message.tool_calls[0].function.arguments.*"
            ]
        );
    }

    #[test]
    fn non_text_content_parts_are_documented_exclusions() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"email": {"action": "redact", "severity": "medium"}}),
            ),
        );
        let email = ["ada", "@", "example.com"].concat();
        let mut body = json!({
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "safe"},
                    {"type": "image_url", "image_url": {"url": email}}
                ]
            }]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert!(outcome.is_clean());
        assert_eq!(body["messages"][0]["content"][1]["image_url"]["url"], email);
    }

    #[test]
    fn phone_detector_requires_separators_and_ignores_bare_digits() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"phone": {"action": "tag", "severity": "low"}}),
            ),
        );
        let phone = ["555", "-123", "-4567"].concat();
        let mut formatted =
            json!({"messages": [{"role": "user", "content": format!("call {phone}")}]});
        let formatted_outcome = engine.inspect_request("standard", &mut formatted).unwrap();
        assert!(!formatted_outcome.is_clean());
        assert_eq!(formatted_outcome.action, DlpAction::Tag);

        let parenthesized = ["(555)", " ", "123-4567"].concat();
        let mut formatted = json!({"messages": [{"role": "user", "content": parenthesized}]});
        assert!(
            !engine
                .inspect_request("standard", &mut formatted)
                .unwrap()
                .is_clean()
        );

        let bare_digits = ["555", "123", "4567"].concat();
        let mut bare =
            json!({"messages": [{"role": "user", "content": format!("order {bare_digits}")}]});
        let bare_outcome = engine.inspect_request("standard", &mut bare).unwrap();
        assert!(
            bare_outcome.is_clean(),
            "bare 10-digit id must not match phone"
        );
    }

    #[test]
    fn private_key_redacts_the_entire_pem_block() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"private_key": {"action": "redact", "severity": "critical"}}),
            ),
        );
        let pem = [
            "-----BEGIN RSA PRIVATE KEY-----\n",
            "MIIEowIBAAKCAQEA7examplebodyline\n",
            "-----END RSA PRIVATE KEY-----",
        ]
        .concat();
        let mut body = json!({
            "messages": [{"role": "user", "content": format!("key:\n{pem}\ndone")}]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert!(outcome.changed);
        let content = body["messages"][0]["content"].as_str().unwrap();
        assert_eq!(content, "key:\n[REDACTED:private_key]\ndone");
        assert!(!content.contains("examplebodyline"));
        assert!(!content.contains("END RSA PRIVATE KEY"));
    }

    fn detector_engine(detector: &str) -> DlpEngine {
        let mut rules = serde_json::Map::new();
        rules.insert(
            detector.to_string(),
            json!({"action": "redact", "severity": "high"}),
        );
        engine(
            DlpMode::Enforce,
            policy(DlpDirection::Input, Value::Object(rules)),
        )
    }

    #[test]
    fn indian_identifier_detectors_validate_formats_and_aadhaar_checksum() {
        let cases = [
            ("pan_india", ["ABCDE", "1234", "F"].concat()),
            ("ifsc_india", ["HDFC", "0", "001234"].concat()),
            ("upi_india", ["payee", "@", "okhdfcbank"].concat()),
            ("aadhaar_india", ["2341", "2341", "2346"].concat()),
            ("aadhaar_india", ["2341", " ", "2341", " ", "2346"].concat()),
        ];
        for (detector, sample) in cases {
            let engine = detector_engine(detector);
            let mut body = json!({"messages": [{"role": "user", "content": sample}]});
            let outcome = engine.inspect_request("standard", &mut body).unwrap();
            assert!(outcome.changed, "{detector} did not redact {sample}");
            assert_eq!(
                body["messages"][0]["content"],
                format!("[REDACTED:{detector}]")
            );
        }

        let aadhaar = detector_engine("aadhaar_india");
        let bad_checksum = ["2341", "2341", "2340"].concat();
        let mut body = json!({"messages": [{"role": "user", "content": bad_checksum}]});
        assert!(
            aadhaar
                .inspect_request("standard", &mut body)
                .unwrap()
                .is_clean()
        );

        let repeated = ["9999", "9999", "9999"].concat();
        let mut body = json!({"messages": [{"role": "user", "content": repeated}]});
        assert!(
            aadhaar
                .inspect_request("standard", &mut body)
                .unwrap()
                .is_clean()
        );

        let upi = detector_engine("upi_india");
        let email = ["ada", "@", "example.com"].concat();
        let mut body = json!({"messages": [{"role": "user", "content": email}]});
        assert!(
            upi.inspect_request("standard", &mut body)
                .unwrap()
                .is_clean()
        );
    }

    #[test]
    fn per_field_actions_are_independent() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({
                    "ssn": {"action": "block", "severity": "critical"},
                    "email": {"action": "redact", "severity": "medium"},
                    "phone": {"action": "tag", "severity": "low"}
                }),
            ),
        );
        let ssn = ["123", "-", "45-6789"].concat();
        let email = ["ada", "@", "example.com"].concat();
        let phone = ["555", "-123", "-4567"].concat();
        let mut body = json!({
            "messages": [
                {"role": "user", "content": format!("ssn {ssn}")},
                {"role": "user", "content": format!("mail {email}")},
                {"role": "user", "content": format!("call {phone}")}
            ]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert_eq!(outcome.action, DlpAction::Block);
        assert!(outcome.changed);
        assert_eq!(body["messages"][0]["content"], format!("ssn {ssn}"));
        assert_eq!(body["messages"][1]["content"], "mail [REDACTED:email]");
        assert_eq!(body["messages"][2]["content"], format!("call {phone}"));
    }

    #[test]
    fn findings_include_offsets_only_when_configured() {
        let mut config = policy(
            DlpDirection::Input,
            json!({"email": {"action": "redact", "severity": "medium"}}),
        );
        let email = ["ada", "@", "example.com"].concat();
        let text = format!("mail {email}");
        let mut body = json!({"messages": [{"role": "user", "content": text.clone()}]});
        let default_engine = DlpEngine::compile(&config).unwrap();
        let no_spans = default_engine
            .inspect_request("standard", &mut body)
            .unwrap();
        assert!(no_spans.findings[0].spans.is_empty());

        config.include_spans = true;
        let engine = DlpEngine::compile(&config).unwrap();
        let mut body = json!({"messages": [{"role": "user", "content": text}]});
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert_eq!(
            outcome.findings[0].spans,
            vec![MatchSpan {
                start: 5,
                len: email.len()
            }]
        );
        assert!(!format!("{outcome:?}").contains(&email));
    }

    #[test]
    fn normalization_counts_a_match_once_and_preserves_adjacent_text() {
        let mut config = policy(DlpDirection::Input, json!({"email":{"action":"redact"}}));
        config.include_spans = true;
        let engine = DlpEngine::compile(&config).unwrap();
        let email = ["recipient", "@", "example.test"].concat();
        let mut text = format!("{email}\u{200B} café");
        let outcome = engine
            .inspect_text("standard", DlpDirection::Input, "content", &mut text)
            .unwrap();
        assert_eq!(text, "[REDACTED:email]\u{200B} café");
        assert_eq!(outcome.findings[0].count, 1);
        assert_eq!(
            outcome.findings[0].spans,
            [MatchSpan {
                start: 0,
                len: email.len()
            }]
        );
    }

    #[test]
    fn detects_zero_width_and_base64_evasions() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"email": {"action": "redact", "severity": "medium"}}),
            ),
        );

        let zero_width_email = ["ada", "\u{200B}", "@", "example.com"].concat();
        let mut body = json!({
            "messages": [{"role": "user", "content": format!("mail {zero_width_email}")}]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert!(outcome.changed, "zero-width email should be detected");
        assert_eq!(body["messages"][0]["content"], "mail [REDACTED:email]");

        let encoded = ["YWRh", "QGV4YW1wbGUuY29t"].concat();
        let mut body = json!({
            "messages": [{"role": "user", "content": format!("data {encoded}")}]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert!(outcome.changed, "base64-encoded email should be detected");
        assert_eq!(body["messages"][0]["content"], "data [REDACTED:email]");

        let benign = "aGVsbG8gd29ybGQh";
        let mut body = json!({
            "messages": [{"role": "user", "content": format!("data {benign}")}]
        });
        let outcome = engine.inspect_request("standard", &mut body).unwrap();
        assert!(outcome.is_clean(), "benign base64 must not trigger email");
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
