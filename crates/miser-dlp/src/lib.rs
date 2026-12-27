//! Inline data-loss-prevention engine.
//!
//! Pure, synchronous, no I/O: compiled policy rules scan the content-bearing
//! fields of chat-completion requests and responses and return an action the
//! gateway applies. Patterns mirror the Sentiel DLP defaults so both services
//! use the same detector vocabulary.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock};

use miser_types::{
    DlpAction, DlpConfig, DlpDestination, DlpDirection, DlpMode, DlpPolicyConfig, DlpRestoreConfig,
    DlpRouteConfig, DlpRuleConfig, DlpSeverity,
};
use regex::{Regex, RegexSet};
use serde_json::Value;

pub mod entities;
mod fields;
mod nlp;
use fields::{visit_request_fields, visit_response_fields};
use nlp::NlpEntities;
pub use nlp::{NlpEntity, NlpField, NlpFindings, NlpPlan, NlpSpan};
pub mod stream;
pub mod vault;

/// Built-in detectors use Sentiel's names for dashboard correlation. Miser also
/// provides `entropy_secret`, filtered by [`entropy_valid`], for credentials
/// that lack a label such as `api_key=`.
const BUILTIN_PATTERNS: &[(&str, &str)] = &[
    ("email", r"[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}"),
    ("ssn", r"\b[0-9]{3}-[0-9]{2}-[0-9]{4}\b"),
    ("credit_card", r"\b(?:\d[ -]*?){13,16}\b"),
    (
        "phone",
        concat!(
            r"(?:\+91[ -]?[6-9][0-9]{4}[ -]?[0-9]{5}",
            r"|\b(?:0[ -]?[6-9][0-9]{4}[ -]?[0-9]{5}|[6-9][0-9]{4}[ -][0-9]{5})",
            r"|(?:\+?1[-. ]?)?(?:\(\d{3}\)[ .-]?|\d{3}[-. ])\d{3}[-. ]\d{4})\b",
        ),
    ),
    (
        "api_key",
        r#"(?i)(?:api[_-]?key|apikey|token|secret|password)\s*[:=]\s*['"]?[a-zA-Z0-9_\-]{20,}['"]?"#,
    ),
    ("aws_key", r"AKIA[0-9A-Z]{16}"),
    (
        "github_token",
        r"gh[pousr]_[A-Za-z0-9]{36,}|\bgithub_pat_[A-Za-z0-9]{22}_[A-Za-z0-9]{59}\b",
    ),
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
    (
        "pan_india",
        r"\b(?i-u:[a-z]{3}[pchfatbljg][a-z][0-9]{4}[a-z])\b",
    ),
    ("aadhaar_india", r"\b[2-9][0-9]{3}(?:[ -]?[0-9]{4}){2}\b"),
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
    WorkLimit,
    ScanUnavailable,
    MalformedStream,
    NlpUnavailable,
    RestoreFailed,
}

impl fmt::Display for DlpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DlpError::UnknownPolicy(name) => write!(f, "unknown DLP policy '{name}'"),
            DlpError::TooLarge => write!(f, "content exceeds the DLP scan limit"),
            DlpError::WorkLimit => write!(f, "content exceeds the DLP work limit"),
            DlpError::ScanUnavailable => write!(f, "DLP scan worker unavailable"),
            DlpError::MalformedStream => {
                write!(f, "streaming response could not be scanned by DLP")
            }
            DlpError::NlpUnavailable => write!(f, "local DLP NLP analysis unavailable"),
            DlpError::RestoreFailed => write!(f, "DLP restoration failed"),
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
    pub shadow: Vec<ShadowFinding>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowFinding {
    pub policy: String,
    pub findings: Vec<Finding>,
}

pub type Redactor<'a> = dyn FnMut(&str, &str, &str) -> Result<String, DlpError> + 'a;

const DEFAULT_MAX_CONTEXT_BYTES: usize = 64 * 1024;
const MAX_CONTEXT_BYTES: usize = 1024 * 1024;

/// Per-policy aggregate limits, shared across all fields in an inspection.
#[derive(Default)]
struct ScanWork {
    bytes: usize,
    rule_bytes: usize,
    context_bytes: usize,
    decoded_bytes: usize,
    base64_tokens: usize,
    hits: usize,
    stopped: bool,
}

impl ScanWork {
    fn charge(counter: &mut usize, amount: usize, max: usize) -> Result<(), DlpError> {
        *counter = counter.saturating_add(amount);
        if *counter > max {
            Err(DlpError::WorkLimit)
        } else {
            Ok(())
        }
    }

    fn scan(&mut self, policy: &CompiledPolicy, bytes: usize) -> Result<(), DlpError> {
        Self::charge(
            &mut self.rule_bytes,
            bytes.saturating_mul(policy.rules.len()),
            64 * 1024 * 1024,
        )?;
        if let Some(limit) = policy.context_limit {
            Self::charge(&mut self.context_bytes, bytes, limit)?;
        }
        Ok(())
    }

    fn hit(&mut self) -> Result<(), DlpError> {
        Self::charge(&mut self.hits, 1, 4096)
    }
}

fn work_limit_finding(field: &str) -> Finding {
    Finding {
        rule: "dlp_scan_limit_exceeded".into(),
        severity: DlpSeverity::Medium,
        field: field.into(),
        count: 1,
        spans: Vec::new(),
    }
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

fn pdf_failure_finding(field: &str, scope: PdfScope) -> Finding {
    Finding {
        rule: match scope {
            PdfScope::Ocr => "pdf_ocr_inspection_failed",
            PdfScope::All | PdfScope::TextOnly => "pdf_inspection_failed",
        }
        .into(),
        severity: DlpSeverity::Medium,
        field: field.into(),
        count: 1,
        spans: Vec::new(),
    }
}

struct CompiledRule {
    name: String,
    qualified: Option<String>,
    action: DlpAction,
    severity: DlpSeverity,
    regex: Option<Regex>,
    contextual: bool,
    nlp_entity: Option<NlpEntity>,
    validate_luhn: bool,
    validate_entropy: bool,
    validate_verhoeff: bool,
    validate_ssn: bool,
    aadhaar_context: Option<AadhaarContext>,
}

#[derive(Clone, Copy)]
struct AadhaarContext {
    threshold: u8,
}

struct CompiledPolicy {
    direction: DlpDirection,
    destinations: Vec<DlpDestination>,
    rules: Vec<CompiledRule>,
    context_limit: Option<usize>,
    nlp_entities: NlpEntities,
    allowlist: Vec<Regex>,
    /// Single-pass prefilter over every rule regex. A miss rules out regex
    /// matches for this view, but not contextual detectors or NLP annotations.
    prefilter: RegexSet,
}

impl CompiledPolicy {
    fn candidate_rules(&self, regex_match: bool) -> impl Iterator<Item = (usize, &CompiledRule)> {
        self.rules
            .iter()
            .enumerate()
            .filter(move |(_, rule)| regex_match || rule.contextual)
    }
}

/// Controls which opted-in PDF policies receive a field or inspection failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfScope {
    /// Selectable text, ancillary fields, or parser failures common to all policies.
    All,
    /// No selectable text on a page: an error only for text-only inspection.
    TextOnly,
    /// Visible text and other fields available only when OCR was requested.
    Ocr,
}

struct PolicyRoutes {
    mode: DlpMode,
    routes: Vec<CompiledPolicy>,
    shadows: Vec<String>,
    bounded_stream: bool,
    input_overflow_threshold_bytes: Option<usize>,
    pdf_attachments: bool,
    pdf_ocr: bool,
    restore: Option<Arc<DlpRestoreConfig>>,
}

impl PolicyRoutes {
    fn pick_scoped(
        &self,
        direction: DlpDirection,
        destination: DlpDestination,
        pdf: Option<PdfScope>,
    ) -> Option<&CompiledPolicy> {
        match pdf {
            Some(PdfScope::All) if !self.pdf_attachments => None,
            Some(PdfScope::TextOnly) if !self.pdf_attachments || self.pdf_ocr => None,
            Some(PdfScope::Ocr) if !self.pdf_ocr => None,
            _ => self.pick(direction, destination),
        }
    }

    fn pick(
        &self,
        direction: DlpDirection,
        destination: DlpDestination,
    ) -> Option<&CompiledPolicy> {
        (self.mode != DlpMode::Off)
            .then(|| {
                self.routes.iter().find(|route| {
                    (route.direction == DlpDirection::Both || route.direction == direction)
                        && (route.destinations.is_empty()
                            || route.destinations.contains(&destination))
                        && !route.rules.is_empty()
                })
            })
            .flatten()
    }
}

pub struct DlpEngine {
    mode: DlpMode,
    enabled: bool,
    default_policy: String,
    max_scan_bytes: usize,
    include_spans: bool,
    provider_destination: DlpDestination,
    policies: HashMap<String, PolicyRoutes>,
}

fn merge_action(left: DlpAction, right: DlpAction) -> DlpAction {
    if left.rank() >= right.rank() {
        left
    } else {
        right
    }
}

fn builtin_pattern(name: &str) -> Option<&'static str> {
    BUILTIN_PATTERNS
        .iter()
        .find(|(detector, _)| *detector == name)
        .map(|(_, pattern)| *pattern)
}

fn compile_rule(
    policy_name: &str,
    policy: &DlpPolicyConfig,
    name: &str,
    rule: &DlpRuleConfig,
    on_match: DlpAction,
    nlp_entity: Option<NlpEntity>,
) -> Result<CompiledRule, String> {
    let entity = rule.pattern.is_none() && entities::NAMES.contains(&name);
    let contextual = entity && policy.experimental_pii == Some(true);
    if entity && ((!contextual && nlp_entity.is_none()) || rule.validate.is_some()) {
        return Err(format!(
            "DLP entity rule '{name}' needs experimental_pii or nlp_entities and no custom validator"
        ));
    }
    let regex = match rule.pattern.as_deref().or_else(|| builtin_pattern(name)) {
        Some(pattern) => Some(
            Regex::new(pattern)
                .map_err(|error| format!("DLP rule '{name}' has an invalid pattern: {error}"))?,
        ),
        None if entity || nlp_entity.is_some() => None,
        None => {
            return Err(format!(
                "DLP rule '{name}' has no pattern and is not an enabled detector"
            ));
        }
    };
    let validate = rule.validate.as_deref().map(str::to_ascii_lowercase);
    let validate = validate.as_deref();
    if let Some(validate) = validate {
        if !matches!(
            validate,
            "luhn" | "entropy" | "verhoeff" | "aadhaar_context"
        ) {
            return Err(format!(
                "DLP rule '{name}' has unknown validator '{validate}'"
            ));
        }
    }
    let builtin = rule.pattern.is_none();
    let builtin_aadhaar = builtin && name == "aadhaar_india";
    let uses_aadhaar_context =
        validate == Some("aadhaar_context") || (builtin_aadhaar && validate != Some("verhoeff"));
    if let Some(threshold) = rule.aadhaar_context_threshold {
        if !uses_aadhaar_context || !matches!(threshold, 1 | 2) {
            return Err(format!(
                "DLP rule '{name}': aadhaar_context_threshold must be 1 or 2 and requires Aadhaar context validation"
            ));
        }
    }
    let aadhaar_context = uses_aadhaar_context.then_some(AadhaarContext {
        threshold: rule.aadhaar_context_threshold.unwrap_or(2),
    });
    Ok(CompiledRule {
        name: name.to_string(),
        qualified: (policy.qualify_redactions == Some(true))
            .then(|| format!("{policy_name}.{name}")),
        action: rule.action.unwrap_or(on_match),
        severity: rule.severity,
        regex,
        contextual,
        nlp_entity,
        validate_luhn: validate == Some("luhn") || (builtin && name == "credit_card"),
        validate_entropy: validate == Some("entropy") || (builtin && name == "entropy_secret"),
        validate_verhoeff: matches!(validate, Some("verhoeff" | "aadhaar_context"))
            || builtin_aadhaar,
        validate_ssn: builtin && name == "ssn",
        aadhaar_context,
    })
}

fn compile_policy(
    name: &str,
    policy: &DlpPolicyConfig,
    route: &DlpRouteConfig,
    max_context_bytes: usize,
) -> Result<CompiledPolicy, String> {
    let mut nlp_entities = NlpEntities::default();
    if policy.nlp_fallback
        && (!policy.nlp_entities.is_empty() || policy.experimental_pii != Some(true))
    {
        return Err(format!(
            "DLP policy '{name}' legacy nlp_fallback requires experimental_pii and no nlp_entities list"
        ));
    }
    if (policy.nlp_fallback || !policy.nlp_entities.is_empty())
        && policy.bounded_stream == Some(true)
    {
        return Err(format!(
            "DLP policy '{name}' NLP analysis cannot use bounded streaming"
        ));
    }
    for label in policy
        .nlp_entities
        .iter()
        .map(String::as_str)
        .chain(policy.nlp_fallback.then_some("person_name"))
    {
        let Some(entity) = NlpEntity::from_rule(label) else {
            return Err(format!(
                "DLP policy '{name}' has unsupported NLP entity '{label}'"
            ));
        };
        if !nlp_entities.insert(entity) {
            return Err(format!("DLP policy '{name}' repeats NLP entity '{label}'"));
        }
        if !policy
            .rules
            .get(label)
            .is_some_and(|rule| rule.pattern.is_none() && rule.validate.is_none())
        {
            return Err(format!(
                "DLP policy '{name}' NLP entity '{label}' needs a matching built-in rule without a custom pattern or validator"
            ));
        }
    }
    let mut rules = Vec::with_capacity(policy.rules.len());
    for (rule_name, rule) in &policy.rules {
        rules.push(compile_rule(
            name,
            policy,
            rule_name,
            rule,
            route.action.unwrap_or(policy.on_match),
            NlpEntity::from_rule(rule_name).filter(|&entity| nlp_entities.contains(entity)),
        )?);
    }
    let mut allowlist = Vec::with_capacity(policy.allowlist.len());
    for pattern in &policy.allowlist {
        let regex = Regex::new(pattern).map_err(|error| {
            format!("DLP policy '{name}' has an invalid allowlist pattern: {error}")
        })?;
        allowlist.push(regex);
    }
    let prefilter = RegexSet::new(
        rules
            .iter()
            .filter_map(|rule| rule.regex.as_ref().map(Regex::as_str)),
    )
    .map_err(|error| format!("DLP policy '{name}' failed to compile its prefilter: {error}"))?;
    Ok(CompiledPolicy {
        direction: route.direction,
        destinations: route.destinations.clone(),
        context_limit: rules
            .iter()
            .any(|rule| rule.contextual)
            .then_some(max_context_bytes),
        nlp_entities,
        rules,
        allowlist,
        prefilter,
    })
}

fn policy_routes(
    name: &str,
    policy: &DlpPolicyConfig,
    global: DlpMode,
) -> Result<PolicyRoutes, String> {
    let max_context_bytes = policy
        .max_context_bytes
        .unwrap_or(DEFAULT_MAX_CONTEXT_BYTES);
    if !(1..=MAX_CONTEXT_BYTES).contains(&max_context_bytes) {
        return Err(format!(
            "DLP policy '{name}' max_context_bytes must be between 1 and {MAX_CONTEXT_BYTES}"
        ));
    }
    let mode = if policy.enabled == Some(false) {
        DlpMode::Off
    } else {
        policy.mode.unwrap_or(global)
    };
    let fallback;
    let routes = if policy.routes.is_empty() {
        fallback = [DlpRouteConfig {
            direction: policy.direction,
            ..Default::default()
        }];
        &fallback[..]
    } else {
        policy.routes.as_slice()
    };
    for (index, route) in routes.iter().enumerate() {
        if route
            .destinations
            .iter()
            .enumerate()
            .any(|(i, dest)| route.destinations[..i].contains(dest))
        {
            return Err(format!(
                "DLP policy '{name}' repeats a destination on one route"
            ));
        }
        for other in &routes[..index] {
            let shared_direction = route.direction == other.direction
                || route.direction == DlpDirection::Both
                || other.direction == DlpDirection::Both;
            let shared_destination = route.destinations.is_empty()
                || other.destinations.is_empty()
                || route
                    .destinations
                    .iter()
                    .any(|dst| other.destinations.contains(dst));
            if shared_direction && shared_destination {
                return Err(format!("DLP policy '{name}' has overlapping routes"));
            }
        }
    }
    if let Some(restore) = &policy.restore {
        if !(1..=300_000).contains(&restore.ttl_ms)
            || !(1..=256).contains(&restore.capacity)
            || restore.trusted_key_ids.is_empty()
            || restore.trusted_key_ids.iter().any(|id| id.is_empty())
            || restore.fields.is_empty()
            || restore
                .fields
                .iter()
                .any(|field| !vault::valid_restore_field(field))
        {
            return Err(format!(
                "DLP policy '{name}' has invalid restore bounds, keys, or tool fields"
            ));
        }
    }
    let routes: Vec<_> = routes
        .iter()
        .map(|route| compile_policy(name, policy, route, max_context_bytes))
        .collect::<Result<_, _>>()?;
    if policy
        .input_overflow_threshold_bytes
        .is_some_and(|threshold| {
            !(1..max_context_bytes).contains(&threshold)
                || !routes.iter().any(|route| {
                    matches!(route.direction, DlpDirection::Input | DlpDirection::Both)
                        && route.context_limit.is_some()
                })
        })
    {
        return Err(format!(
            "DLP policy '{name}' input_overflow_threshold_bytes must be positive and below max_context_bytes, with a contextual input route"
        ));
    }
    if policy.pdf_ocr && !policy.pdf_attachments {
        return Err(format!(
            "DLP policy '{name}' requires pdf_attachments for pdf_ocr"
        ));
    }
    if policy.pdf_attachments
        && !routes.iter().any(|route| {
            matches!(route.direction, DlpDirection::Input | DlpDirection::Both)
                && !route.rules.is_empty()
        })
    {
        return Err(format!(
            "DLP policy '{name}' requires an input route with rules for pdf_attachments"
        ));
    }
    Ok(PolicyRoutes {
        mode,
        routes,
        shadows: policy.shadow_policies.clone(),
        bounded_stream: policy.bounded_stream == Some(true),
        input_overflow_threshold_bytes: policy.input_overflow_threshold_bytes,
        pdf_attachments: policy.pdf_attachments,
        pdf_ocr: policy.pdf_ocr,
        restore: policy.restore.clone().map(Arc::new),
    })
}

impl DlpEngine {
    pub fn compile(config: &DlpConfig) -> Result<Self, String> {
        let mut policies = HashMap::with_capacity(config.policies.len());
        for (name, policy) in &config.policies {
            policies.insert(name.clone(), policy_routes(name, policy, config.mode)?);
        }
        for (name, policy) in &policies {
            for (index, shadow) in policy.shadows.iter().enumerate() {
                if shadow == name
                    || policy.shadows[..index].contains(shadow)
                    || !policies.get(shadow).is_some_and(|other| {
                        other.mode == DlpMode::Monitor && other.shadows.is_empty()
                    })
                {
                    return Err(format!(
                        "DLP policy '{name}' has an invalid shadow policy '{shadow}'"
                    ));
                }
            }
        }
        let enabled = config.mode != DlpMode::Off
            || policies.values().any(|policy| policy.mode != DlpMode::Off);
        if enabled && !policies.contains_key(&config.default_policy) {
            return Err(format!(
                "DLP default_policy '{}' is not defined",
                config.default_policy
            ));
        }
        if config.max_scan_bytes == 0 {
            return Err("DLP max_scan_bytes must be greater than 0".to_string());
        }
        let provider_destination = config.provider_destination.unwrap_or_default();
        if !matches!(
            provider_destination,
            DlpDestination::External | DlpDestination::Internal
        ) {
            return Err("DLP provider_destination must be external or internal".into());
        }
        Ok(Self {
            mode: config.mode,
            enabled,
            default_policy: config.default_policy.clone(),
            max_scan_bytes: config.max_scan_bytes,
            include_spans: config.include_spans,
            provider_destination,
            policies,
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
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

    pub fn provider_destination(&self) -> DlpDestination {
        self.provider_destination
    }

    pub fn policy_mode(&self, name: &str) -> DlpMode {
        self.policies
            .get(name)
            .map_or(DlpMode::Off, |policy| policy.mode)
    }

    pub fn has_rules_for(
        &self,
        name: &str,
        direction: DlpDirection,
        destination: DlpDestination,
    ) -> bool {
        self.policies.get(name).is_some_and(|policy| {
            policy.pick(direction, destination).is_some()
                || policy
                    .shadows
                    .iter()
                    .any(|shadow| self.policies[shadow].pick(direction, destination).is_some())
        })
    }

    pub fn has_output_rules(&self, policy: &str) -> bool {
        self.has_output_rules_for(policy, DlpDestination::External)
    }

    pub fn has_output_rules_for(&self, policy: &str, destination: DlpDestination) -> bool {
        self.has_rules_for(policy, DlpDirection::Output, destination)
    }

    pub fn has_primary_output_for(&self, policy: &str, destination: DlpDestination) -> bool {
        self.policies
            .get(policy)
            .is_some_and(|p| p.pick(DlpDirection::Output, destination).is_some())
    }

    pub fn enforces_input_for(&self, policy: &str, destination: DlpDestination) -> bool {
        self.policies.get(policy).is_some_and(|policy| {
            policy.mode == DlpMode::Enforce
                && policy.pick(DlpDirection::Input, destination).is_some()
        })
    }

    /// Route large original input fields to the overflow worker without
    /// changing the byte or work limits applied by the actual inspection.
    pub fn queues_large_input(
        &self,
        policy: &str,
        destination: DlpDestination,
        body: &mut Value,
    ) -> Result<bool, DlpError> {
        let Some(policy) = self.policies.get(policy) else {
            return Ok(false);
        };
        let Some(threshold) = policy.input_overflow_threshold_bytes else {
            return Ok(false);
        };
        let Some(limit) = policy
            .pick(DlpDirection::Input, destination)
            .and_then(|route| route.context_limit)
        else {
            return Ok(false);
        };
        let mut bytes = 0usize;
        visit_request_fields(body, &mut |_, text| {
            bytes = bytes.saturating_add(text.len())
        });
        if bytes > self.max_scan_bytes || (policy.mode == DlpMode::Enforce && bytes > limit) {
            return Err(DlpError::WorkLimit);
        }
        Ok(bytes > threshold)
    }

    pub fn enforces_output_for(&self, policy: &str, destination: DlpDestination) -> bool {
        self.policy_mode(policy) == DlpMode::Enforce
            && self.has_primary_output_for(policy, destination)
    }

    pub fn needs_cache_sanitization(&self, policy: &str, origin: DlpDestination) -> bool {
        let Some(selected) = self
            .policies
            .get(policy)
            .filter(|p| p.mode == DlpMode::Enforce)
        else {
            return false;
        };
        let Some(cache) = selected.pick(DlpDirection::Output, DlpDestination::Cache) else {
            return false;
        };
        !selected
            .pick(DlpDirection::Output, origin)
            .is_some_and(|route| std::ptr::eq(route, cache))
    }

    pub fn restore_config(&self, policy: &str) -> Option<&Arc<DlpRestoreConfig>> {
        self.policies
            .get(policy)
            .filter(|p| p.mode == DlpMode::Enforce)?
            .restore
            .as_ref()
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn bounded_literals(
        &self,
        policy: &str,
        destination: DlpDestination,
    ) -> Option<(DlpMode, Vec<(&str, &str, DlpAction)>)> {
        let selected = self.policies.get(policy)?;
        let route = selected.pick(DlpDirection::Output, destination)?;
        if !selected.bounded_stream
            || !selected.shadows.is_empty()
            || selected.restore.is_some()
            || !route.allowlist.is_empty()
            || route.context_limit.is_some()
        {
            return None;
        }
        let rules = route
            .rules
            .iter()
            .map(|rule| {
                let literal = rule.regex.as_ref()?.as_str();
                if rule.action == DlpAction::Block
                    || rule.qualified.is_some()
                    || rule.validate_luhn
                    || rule.validate_entropy
                    || rule.validate_verhoeff
                    || rule.validate_ssn
                    || literal.is_empty()
                    || literal.len() > 1024
                    || !literal
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                {
                    return None;
                }
                Some((rule.name.as_str(), literal, rule.action))
            })
            .collect::<Option<Vec<_>>>()?;
        Some((selected.mode, rules))
    }

    pub fn inspect_request(&self, policy: &str, body: &mut Value) -> Result<Outcome, DlpError> {
        self.inspect_request_for(policy, DlpDestination::External, body)
    }

    pub fn inspect_request_for(
        &self,
        policy: &str,
        destination: DlpDestination,
        body: &mut Value,
    ) -> Result<Outcome, DlpError> {
        self.inspect_request_with(policy, destination, body, None)
    }

    pub fn inspect_request_with(
        &self,
        policy: &str,
        destination: DlpDestination,
        body: &mut Value,
        redactor: Option<&mut Redactor<'_>>,
    ) -> Result<Outcome, DlpError> {
        self.inspect_request_with_nlp(policy, destination, body, redactor, None)
    }

    pub fn inspect_response(&self, policy: &str, body: &mut Value) -> Result<Outcome, DlpError> {
        self.inspect_response_for(policy, DlpDestination::External, body)
    }

    pub fn inspect_response_for(
        &self,
        policy: &str,
        destination: DlpDestination,
        body: &mut Value,
    ) -> Result<Outcome, DlpError> {
        self.inspect_response_with_nlp(policy, destination, body, None, None)
    }

    /// Scan one logical field, including reassembled SSE output.
    pub fn inspect_text(
        &self,
        policy: &str,
        direction: DlpDirection,
        field: &str,
        text: &mut String,
    ) -> Result<Outcome, DlpError> {
        self.inspect_text_for(policy, direction, DlpDestination::External, field, text)
    }

    pub fn inspect_text_for(
        &self,
        policy: &str,
        direction: DlpDirection,
        destination: DlpDestination,
        field: &str,
        text: &mut String,
    ) -> Result<Outcome, DlpError> {
        self.inspect_text_with_nlp(policy, direction, destination, field, text, None)
    }

    fn inspect_fields(
        &self,
        policy_name: &str,
        direction: DlpDirection,
        destination: DlpDestination,
        redactor: Option<&mut Redactor<'_>>,
        annotations: Option<&[Vec<NlpSpan>]>,
        visit_fields: impl FnOnce(&mut dyn FnMut(&str, &mut String)),
    ) -> Result<Outcome, DlpError> {
        self.inspect_scoped_fields(
            policy_name,
            direction,
            destination,
            None,
            redactor,
            annotations,
            visit_fields,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn inspect_scoped_fields(
        &self,
        policy_name: &str,
        direction: DlpDirection,
        destination: DlpDestination,
        pdf: Option<PdfScope>,
        mut redactor: Option<&mut Redactor<'_>>,
        annotations: Option<&[Vec<NlpSpan>]>,
        visit_fields: impl FnOnce(&mut dyn FnMut(&str, &mut String)),
    ) -> Result<Outcome, DlpError> {
        if !self.enabled {
            return Ok(Outcome::default());
        }
        let selected = self
            .policies
            .get(policy_name)
            .ok_or_else(|| DlpError::UnknownPolicy(policy_name.to_string()))?;
        let primary = selected.pick_scoped(direction, destination, pdf);
        let mut shadows: Vec<_> = selected
            .shadows
            .iter()
            .filter_map(|name| {
                let route = self.policies[name].pick_scoped(direction, destination, pdf)?;
                Some((name, route, Outcome::default(), ScanWork::default()))
            })
            .collect();
        let mut outcome = Outcome::default();
        let mut work = ScanWork::default();
        let mut error = None;
        let mut annotations = annotations.into_iter().flatten();
        if primary.is_some() || !shadows.is_empty() {
            visit_fields(&mut |field, text| {
                if error.is_some() {
                    return;
                }
                let spans = annotations.next().map_or(&[][..], Vec::as_slice);
                // Shadows inspect the input to this stage, never its redacted
                // replacement, and cannot change the primary verdict or limit.
                for (_, route, observed, shadow_work) in &mut shadows {
                    if !shadow_work.stopped {
                        let result = self.process_field(
                            route,
                            DlpMode::Monitor,
                            field,
                            text,
                            observed,
                            shadow_work,
                            &mut None,
                            spans,
                            pdf.is_some(),
                        );
                        if let Err(failure) = result {
                            shadow_work.stopped = true;
                            if let Some(scope) = pdf {
                                observed.findings.push(pdf_failure_finding(field, scope));
                            } else if failure == DlpError::WorkLimit {
                                observed.findings.push(work_limit_finding(field));
                            }
                        }
                    }
                }
                if let Some(route) = primary.filter(|_| !work.stopped) {
                    error = self
                        .process_field(
                            route,
                            selected.mode,
                            field,
                            text,
                            &mut outcome,
                            &mut work,
                            &mut redactor,
                            spans,
                            pdf.is_some(),
                        )
                        .err();
                    if selected.mode == DlpMode::Monitor && error == Some(DlpError::WorkLimit) {
                        work.stopped = true;
                        error = None;
                        outcome.action = DlpAction::Tag;
                        outcome.findings.push(work_limit_finding(field));
                    }
                }
            });
        }
        if let Some(error) = error {
            return Err(error);
        }
        outcome.shadow = shadows
            .into_iter()
            .filter(|(_, _, outcome, _)| !outcome.is_clean())
            .map(|(name, _, observed, _)| ShadowFinding {
                policy: name.clone(),
                findings: observed.findings,
            })
            .collect();
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    fn process_field(
        &self,
        policy: &CompiledPolicy,
        mode: DlpMode,
        field: &str,
        text: &mut String,
        outcome: &mut Outcome,
        work: &mut ScanWork,
        redactor: &mut Option<&mut Redactor<'_>>,
        annotations: &[NlpSpan],
        pdf: bool,
    ) -> Result<(), DlpError> {
        if text.is_empty() {
            return Ok(());
        }
        work.bytes = work.bytes.saturating_add(text.len());
        if work.bytes > self.max_scan_bytes {
            return Err(DlpError::TooLarge);
        }
        let has_zero_width = !text.is_ascii() && text.chars().any(is_zero_width);
        let has_base64 = BASE64.is_match(text);
        let regex_match = policy.prefilter.is_match(text);
        let has_annotations = !policy.nlp_entities.is_empty() && !annotations.is_empty();
        if policy.context_limit.is_none()
            && !has_annotations
            && !regex_match
            && !has_zero_width
            && !has_base64
        {
            return Ok(());
        }

        struct Hit {
            start: usize,
            end: usize,
            rule: usize,
        }

        let mut hits: Vec<Hit> = Vec::new();
        work.scan(policy, text.len())?;
        for (index, rule) in policy.candidate_rules(regex_match) {
            for span in match_spans(rule, text) {
                work.hit()?;
                hits.push(Hit {
                    start: span.start,
                    end: span.end,
                    rule: index,
                });
            }
        }
        // Zero-width characters inserted inside a secret defeat a direct regex
        // match. Scan a stripped view and map matches back to original spans
        // so redaction also removes the zero-width bytes.
        if has_zero_width {
            if let Some((stripped, index_map)) = strip_zero_width(text) {
                work.scan(policy, stripped.len())?;
                for (index, rule) in policy.candidate_rules(policy.prefilter.is_match(&stripped)) {
                    for span in match_spans(rule, &stripped) {
                        work.hit()?;
                        if is_allowlisted(&policy.allowlist, &stripped[span.clone()]) {
                            continue;
                        }
                        let start = index_map[span.start];
                        let end = index_map[span.end - 1] + 1;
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
                ScanWork::charge(&mut work.base64_tokens, 1, 1024)?;
                ScanWork::charge(
                    &mut work.decoded_bytes,
                    token.len().div_ceil(4) * 3,
                    256 * 1024,
                )?;
                if let Some(decoded) = decode_base64(token.as_str()) {
                    if let Ok(decoded_text) = std::str::from_utf8(&decoded) {
                        let regex_match = policy.prefilter.is_match(decoded_text);
                        if policy.context_limit.is_none() && !regex_match {
                            continue;
                        }
                        work.scan(policy, decoded_text.len())?;
                        for (index, rule) in policy.candidate_rules(regex_match) {
                            if match_spans(rule, decoded_text).next().is_some() {
                                work.hit()?;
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

        if has_annotations {
            let deterministic = hits.len();
            for span in annotations {
                work.hit()?;
                let Some(rule) = policy
                    .rules
                    .iter()
                    .position(|rule| rule.nlp_entity == Some(span.entity))
                else {
                    continue;
                };
                if is_allowlisted(&policy.allowlist, &text[span.start..span.end])
                    || hits[..deterministic].iter().any(|hit| {
                        hit.rule == rule && hit.start <= span.start && span.end <= hit.end
                    })
                {
                    continue;
                }
                hits.push(Hit {
                    start: span.start,
                    end: span.end,
                    rule,
                });
            }
            if hits.len() != deterministic {
                hits.sort_unstable_by_key(|hit| (hit.rule, hit.start, hit.end));
                hits.dedup_by_key(|hit| (hit.rule, hit.start, hit.end));
            }
        }
        if hits.is_empty() {
            return Ok(());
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
                outcome.findings.push(Finding {
                    rule: rule.name.clone(),
                    severity: rule.severity,
                    field: field.to_string(),
                    count,
                    spans,
                });
                let action = if mode == DlpMode::Monitor {
                    DlpAction::Tag
                } else {
                    rule.action
                };
                field_action = merge_action(field_action, action);
            }
        }
        outcome.action = merge_action(outcome.action, field_action);

        if !pdf && mode == DlpMode::Enforce && field_action == DlpAction::Redact {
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
                let rule = &policy.rules[rule_index];
                if let Some(redactor) = redactor.as_deref_mut() {
                    out.push_str(&redactor(field, &rule.name, &text[start..end])?);
                } else {
                    out.push_str("[REDACTED:");
                    out.push_str(rule.qualified.as_deref().unwrap_or(&rule.name));
                    out.push(']');
                }
                cursor = end;
            }
            out.push_str(&text[cursor..]);
            if out != *text {
                *text = out;
                outcome.changed = true;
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

fn match_spans<'a>(
    rule: &'a CompiledRule,
    text: &'a str,
) -> impl Iterator<Item = std::ops::Range<usize>> + 'a {
    let regex = rule.regex.iter().flat_map(move |regex| {
        regex
            .find_iter(text)
            .filter(move |matched| validated_match(rule, text, *matched))
            .map(|matched| matched.range())
    });
    let entities = rule
        .contextual
        .then(|| entities::find(text, &rule.name))
        .into_iter()
        .flatten();
    regex.chain(entities)
}

fn validated_match(rule: &CompiledRule, text: &str, matched: regex::Match<'_>) -> bool {
    let value = matched.as_str();
    !value.is_empty()
        && (!rule.validate_luhn || luhn_valid(value))
        && (!rule.validate_entropy || entropy_valid(value))
        && (!rule.validate_ssn || ssn_valid(value))
        && (!rule.validate_verhoeff || verhoeff_valid(value))
        && rule
            .aadhaar_context
            .is_none_or(|context| context.accepts(text, matched.start(), matched.end()))
}

fn ssn_valid(value: &str) -> bool {
    // The built-in regex supplies three ASCII digit groups in fixed positions.
    let bytes = value.as_bytes();
    !matches!(&bytes[..3], b"000" | b"666" | [b'9', ..])
        && &bytes[4..6] != b"00"
        && &bytes[7..] != b"0000"
}

impl AadhaarContext {
    fn accepts(self, text: &str, start: usize, end: usize) -> bool {
        const WINDOW: usize = 96;
        let mut left = start.saturating_sub(WINDOW);
        while !text.is_char_boundary(left) {
            left += 1;
        }
        let mut right = end.saturating_add(WINDOW).min(text.len());
        while !text.is_char_boundary(right) {
            right -= 1;
        }
        aadhaar_evidence(&text[left..start], true, left != 0)
            .chain(aadhaar_evidence(
                &text[end..right],
                false,
                right != text.len(),
            ))
            // Compare the intervening bytes, not the label lengths. A decoy
            // wins a tie so ambiguous context never enforces Aadhaar.
            .min_by_key(|&(distance, positive, _)| (distance, positive))
            .is_some_and(|(_, positive, score)| positive && score >= self.threshold)
    }
}

fn aadhaar_evidence(
    window: &str,
    preceding: bool,
    clipped: bool,
) -> impl Iterator<Item = (usize, bool, u8)> + '_ {
    let (labels, before, after) = &*AADHAAR_LABELS;
    labels.captures_iter(window).filter_map(move |captures| {
        let label = captures.get(0)?;
        // A byte window edge is not necessarily an actual word boundary.
        let mut gap = if preceding {
            if clipped && label.start() == 0 {
                return None;
            }
            &window[label.end()..]
        } else {
            if clipped && label.end() == window.len() {
                return None;
            }
            &window[..label.start()]
        };
        if preceding
            && gap.starts_with('.')
            && label
                .as_str()
                .get(label.len().saturating_sub(2)..)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case("no"))
        {
            gap = &gap[1..];
        }
        // Do not borrow a label across another number, line, or clause.
        if gap.chars().any(|ch| {
            ch.is_ascii_digit()
                || matches!(
                    ch,
                    '\n' | '\r'
                        | '\u{85}'
                        | '\u{2028}'
                        | '\u{2029}'
                        | ';'
                        | ','
                        | '.'
                        | '!'
                        | '?'
                        | '|'
                        | '।'
                        | '॥'
                )
        }) {
            return None;
        }
        let direct = (if preceding { before } else { after }).is_match(gap);
        Some((
            gap.len(),
            captures.name("aadhaar").is_some(),
            if direct { 2 } else { 1 },
        ))
    })
}

static AADHAAR_LABELS: LazyLock<(Regex, Regex, Regex)> = LazyLock::new(|| {
    let labels = Regex::new(concat!(
        r"(?ix)(?:\b|_)(?:(?P<aadhaar>aadhaar|aadhar|uidai|uid|आधार|kyc)",
        r"|utr|booking|order|awb|txn|transaction|ref(?:erence)?|roll|invoice|tracking)",
        r"(?:[\p{Zs}\t_-]*(?:number|num|no|id|card|code|is|ka|नंबर|संख्या|है))*\b",
    ))
    .expect("Aadhaar context labels regex");
    let before = Regex::new(r#"\A[\p{Zs}\t"'`:=\x23*\-(\[]*\z"#)
        .expect("Aadhaar introducing label connector regex");
    let after = Regex::new(
        r"(?i)\A[\p{Zs}\t]*(?:\([\p{Zs}\t]*|is[\p{Zs}\t]+(?:(?:my|the|an?)[\p{Zs}\t]+)?)\z",
    )
    .expect("Aadhaar trailing annotation connector regex");
    (labels, before, after)
});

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
    let mut digits = [0; 12];
    let mut count = 0;
    for byte in value.bytes() {
        match byte {
            b' ' | b'-' => continue,
            b'0'..=b'9' if count < digits.len() => {
                digits[count] = byte - b'0';
                count += 1;
            }
            _ => return false,
        }
    }
    if count != digits.len() || digits.iter().all(|digit| *digit == digits[0]) {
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
            ..Default::default()
        }
    }

    #[test]
    fn match_work_budget_is_shared_between_fields_and_monitor_stays_observational() {
        let config = policy(
            DlpDirection::Input,
            json!({"fixture":{"pattern":"review-marker","action":"block"}}),
        );
        let mut request = json!({"messages":[{"content":"review-marker ".repeat(2500)},{"content":"review-marker ".repeat(2500)}]});
        assert_eq!(
            engine(DlpMode::Enforce, config.clone()).inspect_request("standard", &mut request),
            Err(DlpError::WorkLimit)
        );
        let expected = request.clone();
        let monitored = engine(DlpMode::Monitor, config)
            .inspect_request("standard", &mut request)
            .unwrap();
        assert_eq!(monitored.action, DlpAction::Tag);
        assert_eq!(request, expected);
        assert!(
            monitored
                .findings
                .iter()
                .any(|finding| finding.rule == "dlp_scan_limit_exceeded")
        );
    }

    #[test]
    fn contextual_budget_counts_fields_and_normalized_views_together() {
        let text = "safe context for the draft file.";
        let mut config = policy(DlpDirection::Input, json!(["person_name"]));
        let contextual = config.policies.get_mut("standard").unwrap();
        contextual.experimental_pii = Some(true);
        contextual.max_context_bytes = Some(2 * text.len());
        let engine = engine(DlpMode::Enforce, config);

        let mut at_limit = json!({"messages":[{"content":text},{"content":text}]});
        assert!(
            engine
                .inspect_request("standard", &mut at_limit)
                .unwrap()
                .is_clean()
        );
        let mut over_limit = json!({"messages":[{"content":text},{"content":format!("{text}!")}]});
        assert_eq!(
            engine.inspect_request("standard", &mut over_limit),
            Err(DlpError::WorkLimit)
        );

        // Neither the original nor the stripped view exceeds the cap alone.
        let mut normalized = json!({"messages":[{"content":format!("{text}\u{200b}")}]});
        assert_eq!(
            engine.inspect_request("standard", &mut normalized),
            Err(DlpError::WorkLimit)
        );
    }

    #[test]
    fn mixed_policy_preserves_matches_in_every_text_view() {
        let mut config = policy(DlpDirection::Input, json!(["person_name", "email"]));
        config
            .policies
            .get_mut("standard")
            .unwrap()
            .experimental_pii = Some(true);
        let engine = engine(DlpMode::Enforce, config);
        for (input, expected) in [
            (
                "recipient: Neris Embervale",
                "recipient: [REDACTED:person_name]",
            ),
            (
                "recipient: Neris\u{2060} Embervale",
                "recipient: [REDACTED:person_name]",
            ),
            (
                "cmVjaXBpZW50OiBOZXJpcyBFbWJlcnZhbGU=",
                "[REDACTED:person_name]",
            ),
            ("desk\u{2060}@example.test", "[REDACTED:email]"),
            ("YWRhQGV4YW1wbGUuY29t", "[REDACTED:email]"),
        ] {
            let mut text = input.to_owned();
            let outcome = engine
                .inspect_text("standard", DlpDirection::Input, "content", &mut text)
                .unwrap();
            assert_eq!(outcome.action, DlpAction::Redact);
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn action_merge_is_associative_and_commutative() {
        let actions = [
            DlpAction::Allow,
            DlpAction::Tag,
            DlpAction::Redact,
            DlpAction::Block,
        ];
        for a in actions {
            for b in actions {
                assert_eq!(merge_action(a, b), merge_action(b, a));
                for c in actions {
                    assert_eq!(
                        merge_action(merge_action(a, b), c),
                        merge_action(a, merge_action(b, c))
                    );
                }
            }
        }
    }

    #[test]
    fn overlapping_destination_routes_are_rejected() {
        let config = serde_json::from_value(json!({
            "mode":"off", "default_policy":"standard", "policies":{"standard":{
                "mode":"enforce", "rules":["email"], "route":[
                    {"direction":"both", "destinations":["external"]},
                    {"direction":"output"}
                ]
            }}
        }))
        .unwrap();
        assert!(
            DlpEngine::compile(&config)
                .err()
                .unwrap()
                .contains("overlapping routes")
        );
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
    fn phone_detector_redacts_formatted_numbers_and_ignores_bare_digits() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"phone": {"action": "redact", "severity": "low"}}),
            ),
        );
        let mut text = "Call 555-123-4567 or (555) 123-4567, then +91-9876543210 and 09876543210 about order 9876543210".to_string();
        let outcome = engine
            .inspect_text_for(
                "standard",
                DlpDirection::Input,
                DlpDestination::External,
                "content",
                &mut text,
            )
            .unwrap();
        assert_eq!(outcome.action, DlpAction::Redact);
        assert_eq!(
            text,
            "Call [REDACTED:phone] or [REDACTED:phone], then [REDACTED:phone] and [REDACTED:phone] about order 9876543210"
        );
    }

    #[test]
    fn fine_grained_github_token_is_redacted_but_its_prefix_is_not() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"github_token": {"action": "redact"}}),
            ),
        );
        // The repeated characters are a test-only value, not an issued credential.
        let mut text = format!(
            "Credential: github_pat_{}_{}; prefix: github_pat_",
            "A".repeat(22),
            "B".repeat(59)
        );
        let outcome = engine
            .inspect_text("standard", DlpDirection::Input, "content", &mut text)
            .unwrap();
        assert_eq!(outcome.action, DlpAction::Redact);
        assert_eq!(
            text,
            "Credential: [REDACTED:github_token]; prefix: github_pat_"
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
            ("pan_india", ["ABCPD", "1234", "F"].concat()),
            ("pan_india", ["abcpd", "1234", "f"].concat()),
            ("ifsc_india", ["HDFC", "0", "001234"].concat()),
            ("upi_india", ["payee", "@", "okhdfcbank"].concat()),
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
        let bad_checksum = ["UID: ", "2341", "2341", "2340"].concat();
        let mut body = json!({"messages": [{"role": "user", "content": bad_checksum}]});
        assert!(
            aadhaar
                .inspect_request("standard", &mut body)
                .unwrap()
                .is_clean()
        );

        let repeated = ["Aadhaar: ", "9999", "9999", "9999"].concat();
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
    fn aadhaar_context_redacts_only_the_locally_labelled_value() {
        let engine = detector_engine("aadhaar_india");
        let mut text = "BookingId: 234123412346; आधार: 2341-2341-2346".to_string();
        engine
            .inspect_text_for(
                "standard",
                DlpDirection::Input,
                DlpDestination::External,
                "content",
                &mut text,
            )
            .unwrap();
        assert_eq!(
            text,
            "BookingId: 234123412346; आधार: [REDACTED:aadhaar_india]"
        );
    }

    #[test]
    fn aadhaar_default_does_not_enforce_bare_or_decoy_values() {
        let value = ["2341", "2341", "2346"].concat();
        let unrelated = "शब्द ".repeat(32);
        let cases = [
            value.clone(),
            format!("Aadhaar check in progress, UTR: {value}"),
            format!("KYC BookingId: {value}"),
            format!("AWB: {value} (Aadhaar)"),
            format!("Aadhaar verification pending for roll number: {value}"),
            format!("Aadhaar entered earlier\n{value}"),
            format!("UID: {unrelated}{value}"),
        ];
        for action in ["block", "redact"] {
            let engine = engine(
                DlpMode::Enforce,
                policy(
                    DlpDirection::Input,
                    json!({"aadhaar_india": {"action": action}}),
                ),
            );
            for sample in &cases {
                let mut body = json!({"messages": [{"role": "user", "content": sample}]});
                let outcome = engine.inspect_request("standard", &mut body).unwrap();
                assert!(!outcome.is_blocked() && !outcome.changed, "{sample}");
                assert_eq!(body["messages"][0]["content"], sample.as_str());
            }
            let mut body =
                json!({"messages": [{"role": "user", "content": format!("KYC: {value}")}]});
            let outcome = engine.inspect_request("standard", &mut body).unwrap();
            assert_eq!(outcome.action.as_str(), action);
        }
    }

    #[test]
    fn aadhaar_context_threshold_allows_nearby_evidence_without_overriding_decoys() {
        let value = ["2341", "2341", "2346"].concat();
        for (rule, nearby_redacted) in [
            (json!({}), false),
            (json!({"aadhaar_context_threshold": 1}), true),
        ] {
            let engine = engine(
                DlpMode::Enforce,
                policy(DlpDirection::Input, json!({"aadhaar_india": rule})),
            );
            let mut text = format!(
                "UIDAI no. {value}; Aadhaar supplied by user {value}; KYC confirmed for roll number {value}; Aadhaar verification {value} (UTR); Roll form asks for UID: {value}; {value} is my Aadhaar; Aadhaar। {value}; UID\u{2028}{value}"
            );
            let outcome = engine
                .inspect_text_for(
                    "standard",
                    DlpDirection::Input,
                    DlpDestination::External,
                    "content",
                    &mut text,
                )
                .unwrap();
            let redacted = "[REDACTED:aadhaar_india]";
            let nearby = if nearby_redacted { redacted } else { &value };
            assert_eq!(outcome.action, DlpAction::Redact);
            assert_eq!(
                text,
                format!(
                    "UIDAI no. {redacted}; Aadhaar supplied by user {nearby}; KYC confirmed for roll number {value}; Aadhaar verification {value} (UTR); Roll form asks for UID: {redacted}; {redacted} is my Aadhaar; Aadhaar। {value}; UID\u{2028}{value}"
                )
            );
        }
    }

    #[test]
    fn aadhaar_context_threshold_requires_context_validation() {
        for rule in [
            json!({"aadhaar_context_threshold": 0}),
            json!({"aadhaar_context_threshold": 3}),
            json!({"validate": "verhoeff", "aadhaar_context_threshold": 1}),
            json!({"pattern": "[0-9]{12}", "aadhaar_context_threshold": 1}),
        ] {
            let config = serde_json::from_value(json!({
                "mode": "enforce",
                "default_policy": "standard",
                "policies": {"standard": {"rules": {"aadhaar_india": rule}}}
            }))
            .unwrap();
            let error = DlpEngine::compile(&config).err().unwrap();
            assert!(error.contains("aadhaar_context_threshold"), "{error}");
        }
    }

    #[test]
    fn aadhaar_context_can_require_a_label_or_use_explicit_checksum_only() {
        for (rule, expected) in [
            (
                json!({"validate": "aadhaar_context"}),
                "234123412346; order 234123412346; UID: [REDACTED:aadhaar_india]",
            ),
            (
                json!({"pattern": "[0-9]{12}", "validate": "verhoeff"}),
                "[REDACTED:aadhaar_india]; order [REDACTED:aadhaar_india]; UID: 2341 2341 2346",
            ),
            (
                json!({"validate": "verhoeff"}),
                "[REDACTED:aadhaar_india]; order [REDACTED:aadhaar_india]; UID: [REDACTED:aadhaar_india]",
            ),
        ] {
            let engine = engine(
                DlpMode::Enforce,
                policy(DlpDirection::Input, json!({"aadhaar_india": rule})),
            );
            let mut text = "234123412346; order 234123412346; UID: 2341 2341 2346".to_string();
            engine
                .inspect_text_for(
                    "standard",
                    DlpDirection::Input,
                    DlpDestination::External,
                    "content",
                    &mut text,
                )
                .unwrap();
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn custom_ssn_pattern_does_not_apply_automatic_builtin_validation() {
        let engine = engine(
            DlpMode::Enforce,
            policy(
                DlpDirection::Input,
                json!({"ssn": {"pattern": "[a-z]{3}-[0-9]{4}"}}),
            ),
        );
        let mut text = "employee abc-0000".to_string();
        engine
            .inspect_text_for(
                "standard",
                DlpDirection::Input,
                DlpDestination::External,
                "content",
                &mut text,
            )
            .unwrap();
        assert_eq!(text, "employee [REDACTED:ssn]");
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
