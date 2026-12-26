//! Hot-reloadable DLP runtime and asynchronous Sentiel audit sink.
//!
//! The engine is compiled per configuration generation and swapped atomically.
//! Requests snapshot the engine once at entry so a concurrent reload cannot
//! mix policies between input and output scanning. Admin updates keep a short
//! generation history for rollback and never re-send the Sentiel token.

use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use miser_dlp::{DlpEngine, Outcome};
use miser_types::{DlpConfig, DlpMode, DlpSentielConfig, DlpSeverity};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::dlp_approval::{
    ApprovalRecord, DlpApprovalConfig, MAX_CANDIDATE_BYTES, PendingChanges, SignedGeneration,
};
use crate::metrics::Metrics;

const DLP_HISTORY_LIMIT: usize = 20;

/// Shared DLP state for the gateway.
#[derive(Clone)]
pub struct DlpRuntime {
    inner: Arc<RwLock<RuntimeState>>,
    events: Option<DlpEventSink>,
}

struct RuntimeState {
    engine: Arc<DlpEngine>,
    config: DlpConfig,
    generation: u64,
    signature: Option<SignedGeneration>,
    history: VecDeque<HistoryEntry>,
    approval: Option<ApprovalRuntime>,
}

struct HistoryEntry {
    generation: u64,
    config: DlpConfig,
    signature: Option<SignedGeneration>,
}

struct ApprovalRuntime {
    config: DlpApprovalConfig,
    pending: PendingChanges,
}

/// Context attached to a DLP finding event. Metadata only: findings never
/// carry matched values.
#[derive(Debug, Clone)]
pub struct DlpEventContext {
    pub request_id: String,
    pub policy: String,
    pub phase: &'static str,
    pub key_id: Option<String>,
    pub model: Option<String>,
    pub tier: Option<String>,
}

impl DlpEventContext {
    pub fn input(request_id: &str, policy: &str, key_id: Option<&str>) -> Self {
        Self {
            request_id: request_id.to_string(),
            policy: policy.to_string(),
            phase: "input",
            key_id: key_id.map(str::to_string),
            model: None,
            tier: None,
        }
    }

    pub fn output(
        request_id: &str,
        policy: &str,
        key_id: Option<&str>,
        model: Option<&str>,
        tier: Option<&str>,
    ) -> Self {
        Self {
            request_id: request_id.to_string(),
            policy: policy.to_string(),
            phase: "output",
            key_id: key_id.map(str::to_string),
            model: model.map(str::to_string),
            tier: tier.map(str::to_string),
        }
    }
}

#[derive(Debug)]
pub enum DlpChangeError {
    Invalid(String),
    KeyPolicyConflict(String),
    ApprovalRequired,
    ApprovalDisabled,
    Unauthorized,
    PendingFull,
    PendingNotFound,
    StaleGeneration,
    CandidateMismatch,
    Integrity,
}

impl DlpRuntime {
    #[cfg(test)]
    pub fn new(config: DlpConfig, metrics: Arc<Metrics>) -> Result<Self, String> {
        Self::new_with_approval(config, metrics, None)
    }

    pub fn new_with_approval(
        config: DlpConfig,
        metrics: Arc<Metrics>,
        approval: Option<DlpApprovalConfig>,
    ) -> Result<Self, String> {
        let engine = Arc::new(DlpEngine::compile(&config)?);
        let signature = approval
            .as_ref()
            .map(|approval| approval.sign(1, config_hash(&config), None))
            .transpose()
            .map_err(|_| "DLP startup generation signature verification failed".to_string())?;
        let events = if config.sentiel.enabled {
            Some(DlpEventSink::new(&config.sentiel, metrics)?)
        } else {
            None
        };
        Ok(Self {
            inner: Arc::new(RwLock::new(RuntimeState {
                engine,
                config,
                generation: 1,
                signature,
                history: VecDeque::new(),
                approval: approval.map(|config| ApprovalRuntime {
                    config,
                    pending: PendingChanges::default(),
                }),
            })),
            events,
        })
    }

    pub fn snapshot(&self) -> Arc<DlpEngine> {
        self.snapshot_with_generation().0
    }

    pub fn snapshot_with_generation(&self) -> (Arc<DlpEngine>, u64) {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        (Arc::clone(&state.engine), state.generation)
    }

    pub fn config(&self) -> DlpConfig {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .clone()
    }

    pub fn policy_exists(&self, name: &str) -> bool {
        self.snapshot().policy_exists(name)
    }

    /// Apply a direct engine-configuration change atomically. Sink settings are
    /// startup-only; changes to or from enforcement require approval when enabled.
    pub fn update_engine(
        &self,
        update: impl FnOnce(&mut DlpConfig) -> Result<(), String>,
    ) -> Result<Value, DlpChangeError> {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let candidate = state.updated_candidate(update)?;
        if candidate != state.config {
            state.allow_direct_change(&candidate)?;
            let engine = DlpEngine::compile(&candidate).map_err(DlpChangeError::Invalid)?;
            state.publish(candidate, engine, None)?;
        }
        Ok(status_value(&state))
    }

    pub fn rollback(
        &self,
        generation: Option<u64>,
        key_policy_conflict: impl FnOnce(&DlpConfig) -> Option<String>,
    ) -> Result<Value, DlpChangeError> {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let (candidate, _) = state.rollback_candidate(generation)?;
        state.allow_direct_change(&candidate)?;
        check_key_policies(&candidate, key_policy_conflict)?;
        let engine = DlpEngine::compile(&candidate).map_err(DlpChangeError::Invalid)?;
        state.publish(candidate, engine, None)?;
        Ok(status_value(&state))
    }

    pub fn authorize_proposer(&self, credential: &str) -> Result<(), DlpChangeError> {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        state.authorize(|config| config.is_proposer(credential))
    }

    pub fn authorize_approver(&self, credential: &str) -> Result<(), DlpChangeError> {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        state.authorize(|config| config.is_approver(credential))
    }

    pub fn propose_change(
        &self,
        credential: &str,
        update: impl FnOnce(&mut DlpConfig) -> Result<(), String>,
        key_policy_conflict: impl FnOnce(&DlpConfig) -> Option<String>,
    ) -> Result<Value, DlpChangeError> {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        state.authorize(|config| config.is_proposer(credential))?;
        let candidate = state.updated_candidate(update)?;
        if candidate == state.config {
            return Err(DlpChangeError::Invalid(
                "no DLP changes to propose".to_string(),
            ));
        }
        state.propose(candidate, None, key_policy_conflict)
    }

    pub fn propose_rollback(
        &self,
        credential: &str,
        generation: Option<u64>,
        key_policy_conflict: impl FnOnce(&DlpConfig) -> Option<String>,
    ) -> Result<Value, DlpChangeError> {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        state.authorize(|config| config.is_proposer(credential))?;
        let (candidate, target) = state.rollback_candidate(generation)?;
        state.propose(candidate, Some(target), key_policy_conflict)
    }

    pub fn preview(&self, credential: &str, id: Uuid) -> Result<Value, DlpChangeError> {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        state.authorize(|config| config.is_approver(credential))?;
        let approval = state
            .approval
            .as_ref()
            .ok_or(DlpChangeError::ApprovalDisabled)?;
        approval.pending.preview(id, state.generation)
    }

    pub fn approve(
        &self,
        credential: &str,
        id: Uuid,
        candidate_hash: &str,
        key_policy_conflict: impl FnOnce(&DlpConfig) -> Option<String>,
    ) -> Result<Value, DlpChangeError> {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let generation = state.generation;
        let approval = state
            .approval
            .as_mut()
            .ok_or(DlpChangeError::ApprovalDisabled)?;
        if !approval.config.is_approver(credential) {
            return Err(DlpChangeError::Unauthorized);
        }
        let (mut candidate, record) = approval.pending.take(id, generation, candidate_hash)?;
        let actual_hash = config_hash(&candidate);
        if actual_hash != candidate_hash {
            return Err(DlpChangeError::Integrity);
        }
        candidate
            .sentiel
            .token
            .clone_from(&state.config.sentiel.token);
        check_key_policies(&candidate, key_policy_conflict)?;
        let engine = DlpEngine::compile(&candidate).map_err(DlpChangeError::Invalid)?;
        state.publish(candidate, engine, Some((actual_hash, record)))?;
        Ok(status_value(&state))
    }

    pub fn status_value(&self) -> Value {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        status_value(&state)
    }

    pub fn versions_value(&self) -> Value {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut versions = Vec::with_capacity(state.history.len() + 1);
        for entry in &state.history {
            versions.push(state.version_value(
                entry.generation,
                &entry.config,
                entry.signature.as_ref(),
            ));
        }
        let mut current =
            state.version_value(state.generation, &state.config, state.signature.as_ref());
        current["current"] = Value::Bool(true);
        versions.push(current);
        json!({
            "generation": state.generation,
            "versions": versions,
        })
    }

    /// Emit finding metadata to Sentiel when the sink is enabled. Dropped
    /// events never affect the request path.
    pub fn emit_findings(
        &self,
        ctx: &DlpEventContext,
        outcome: &Outcome,
        verdict: &str,
        mode: DlpMode,
    ) {
        let Some(sink) = &self.events else {
            return;
        };
        if !outcome.findings.is_empty() {
            emit_event(
                sink,
                ctx,
                &outcome.findings,
                outcome.action,
                verdict,
                mode,
                None,
            );
        }
        for shadow in &outcome.shadow {
            emit_event(
                sink,
                ctx,
                &shadow.findings,
                miser_types::DlpAction::Tag,
                "tagged",
                DlpMode::Monitor,
                Some(&shadow.policy),
            );
        }
    }
}

fn emit_event(
    sink: &DlpEventSink,
    ctx: &DlpEventContext,
    findings: &[miser_dlp::Finding],
    action: miser_types::DlpAction,
    verdict: &str,
    mode: DlpMode,
    shadow: Option<&str>,
) {
    let severity = findings
        .iter()
        .map(|finding| finding.severity)
        .max()
        .unwrap_or(DlpSeverity::Medium);
    let findings: Vec<Value> = findings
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
    let mut event = json!({
        "source": "miser",
        "session_id": &ctx.request_id,
        "principal_id": ctx.key_id.as_deref(),
        "event_type": "llm_cost",
        "severity": severity.as_str(),
        "data": {
            "kind": "dlp_finding",
            "request_id": &ctx.request_id,
            "policy": shadow.unwrap_or(&ctx.policy),
            "phase": ctx.phase,
            "verdict": verdict,
            "action": action.as_str(),
            "mode": mode.as_str(),
            "findings": findings,
            "key_id": ctx.key_id.as_deref(),
            "model": ctx.model.as_deref(),
            "tier": ctx.tier.as_deref(),
            "timestamp": unix_now(),
        }
    });
    if shadow.is_some() {
        event["data"]["enforced"] = Value::Bool(false);
    }
    sink.try_send(event);
}

impl RuntimeState {
    fn updated_candidate(
        &self,
        update: impl FnOnce(&mut DlpConfig) -> Result<(), String>,
    ) -> Result<DlpConfig, DlpChangeError> {
        let mut candidate = self.config.clone();
        update(&mut candidate).map_err(DlpChangeError::Invalid)?;
        candidate.sentiel.clone_from(&self.config.sentiel);
        Ok(candidate)
    }

    fn allow_direct_change(&self, candidate: &DlpConfig) -> Result<(), DlpChangeError> {
        if self.approval.is_some() && (can_enforce(&self.config) || can_enforce(candidate)) {
            return Err(DlpChangeError::ApprovalRequired);
        }
        Ok(())
    }

    fn authorize(
        &self,
        authenticate: impl FnOnce(&DlpApprovalConfig) -> bool,
    ) -> Result<(), DlpChangeError> {
        let approval = self
            .approval
            .as_ref()
            .ok_or(DlpChangeError::ApprovalDisabled)?;
        if !authenticate(&approval.config) {
            return Err(DlpChangeError::Unauthorized);
        }
        Ok(())
    }

    fn rollback_candidate(
        &self,
        generation: Option<u64>,
    ) -> Result<(DlpConfig, u64), DlpChangeError> {
        let target = match generation {
            Some(generation) => self
                .history
                .iter()
                .rev()
                .find(|entry| entry.generation == generation)
                .ok_or_else(|| {
                    DlpChangeError::Invalid(format!(
                        "no DLP configuration at generation {generation}"
                    ))
                })?,
            None => self.history.back().ok_or_else(|| {
                DlpChangeError::Invalid(
                    "no previous DLP configuration is available to roll back to".to_string(),
                )
            })?,
        };
        if let Some(approval) = &self.approval {
            let signature = target.signature.as_ref().ok_or(DlpChangeError::Integrity)?;
            approval
                .config
                .verify(target.generation, &config_hash(&target.config), signature)?;
        }
        let mut candidate = target.config.clone();
        candidate.sentiel.clone_from(&self.config.sentiel);
        Ok((candidate, target.generation))
    }

    fn propose(
        &mut self,
        mut candidate: DlpConfig,
        rollback_generation: Option<u64>,
        key_policy_conflict: impl FnOnce(&DlpConfig) -> Option<String>,
    ) -> Result<Value, DlpChangeError> {
        // The literal sink credential is startup-only and never stored in proposals.
        candidate.sentiel.token = None;
        let (hash, len) = canonical_config_hash(&candidate);
        if len > MAX_CANDIDATE_BYTES {
            return Err(DlpChangeError::Invalid(format!(
                "DLP approval candidate exceeds {MAX_CANDIDATE_BYTES} canonical bytes"
            )));
        }
        check_key_policies(&candidate, key_policy_conflict)?;
        DlpEngine::compile(&candidate).map_err(DlpChangeError::Invalid)?;
        self.approval
            .as_mut()
            .ok_or(DlpChangeError::ApprovalDisabled)?
            .pending
            .insert(self.generation, hash, candidate, rollback_generation)
    }

    fn publish(
        &mut self,
        config: DlpConfig,
        engine: DlpEngine,
        record: Option<(String, ApprovalRecord)>,
    ) -> Result<(), DlpChangeError> {
        let (generation, signature) = if let Some(approval) = &self.approval {
            let generation = self
                .generation
                .checked_add(1)
                .ok_or(DlpChangeError::Integrity)?;
            let (hash, record) = match record {
                Some((hash, record)) => (hash, Some(record)),
                None => (config_hash(&config), None),
            };
            let signature = approval.config.sign(generation, hash, record)?;
            (generation, Some(signature))
        } else {
            (self.generation.saturating_add(1), None)
        };
        self.history.push_back(HistoryEntry {
            generation: std::mem::replace(&mut self.generation, generation),
            config: std::mem::replace(&mut self.config, config),
            signature: std::mem::replace(&mut self.signature, signature),
        });
        if self.history.len() > DLP_HISTORY_LIMIT {
            self.history.pop_front();
        }
        self.engine = Arc::new(engine);
        Ok(())
    }

    fn version_value(
        &self,
        generation: u64,
        config: &DlpConfig,
        signature: Option<&SignedGeneration>,
    ) -> Value {
        let mut value = json!({
            "generation": generation,
            "config_hash": generation_hash(config, signature),
            "mode": config.mode.as_str(),
            "default_policy": config.default_policy,
            "policies": config.policies.keys().collect::<Vec<_>>(),
        });
        decorate_generation(&mut value, config, self.approval.as_ref(), signature);
        value
    }
}

fn can_enforce(config: &DlpConfig) -> bool {
    config.mode == DlpMode::Enforce
        || config
            .policies
            .values()
            .any(|policy| policy.enabled != Some(false) && policy.mode == Some(DlpMode::Enforce))
}

fn check_key_policies(
    config: &DlpConfig,
    key_policy_conflict: impl FnOnce(&DlpConfig) -> Option<String>,
) -> Result<(), DlpChangeError> {
    match key_policy_conflict(config) {
        Some(message) => Err(DlpChangeError::KeyPolicyConflict(message)),
        None => Ok(()),
    }
}

fn resolve_sentiel_token(config: &DlpSentielConfig) -> Result<Option<String>, String> {
    if let Some(token) = std::env::var(&config.token_env)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        return Ok(Some(token));
    }
    if let Some(path) = config
        .token_file
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let token = std::fs::read_to_string(path)
            .map_err(|error| format!("failed to read dlp.sentiel.token_file '{path}': {error}"))?
            .trim()
            .to_string();
        return Ok((!token.is_empty()).then_some(token));
    }
    Ok(config
        .token
        .clone()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty()))
}

fn status_value(state: &RuntimeState) -> Value {
    let sentiel = &state.config.sentiel;
    let mut value = json!({
        "generation": state.generation,
        "config_hash": generation_hash(&state.config, state.signature.as_ref()),
        "mode": state.config.mode.as_str(),
        "default_policy": state.config.default_policy,
        "max_scan_bytes": state.config.max_scan_bytes,
        "policies": state.config.policies,
        "sentiel": {
            "enabled": sentiel.enabled,
            "url": sentiel.url,
            "token_env": sentiel.token_env,
            "token_file": sentiel.token_file,
            "token_configured": sentiel.token.is_some() || sentiel.token_file.is_some(),
            "timeout_ms": sentiel.timeout_ms,
            "queue_capacity": sentiel.queue_capacity,
        },
    });
    decorate_generation(
        &mut value,
        &state.config,
        state.approval.as_ref(),
        state.signature.as_ref(),
    );
    value
}

fn decorate_generation(
    value: &mut Value,
    config: &DlpConfig,
    approval: Option<&ApprovalRuntime>,
    signature: Option<&SignedGeneration>,
) {
    if let Some((approval, signature)) = approval.zip(signature) {
        value["signing"] = approval.config.signing_metadata(signature);
    }
    let metadata = config
        .policies
        .iter()
        .map(|(name, policy)| {
            let restore = policy.restore.as_ref().map(|restore| {
                json!({
                    "ttl_ms": restore.ttl_ms,
                    "capacity": restore.capacity,
                })
            });
            let enabled = policy.enabled != Some(false);
            let mode = if enabled {
                policy.mode.unwrap_or(config.mode)
            } else {
                DlpMode::Off
            };
            let routes = if policy.routes.is_empty() {
                json!([{"direction": policy.direction, "action": policy.on_match}])
            } else {
                json!(policy.routes)
            };
            (
                name.clone(),
                json!({
                    "policy_hash": hash_json(policy).0,
                    "mode": mode.as_str(),
                    "enabled": enabled,
                    "direction": policy.direction,
                    "on_match": policy.on_match,
                    "route": routes,
                    "shadow_policies": policy.shadow_policies,
                    "qualify_redactions": policy.qualify_redactions.unwrap_or(false),
                    "bounded_stream": policy.bounded_stream.unwrap_or(false),
                    "experimental_pii": policy.experimental_pii.unwrap_or(false),
                    "nlp_fallback": policy.nlp_fallback,
                    "nlp_entities": policy.nlp_entities,
                    "restore": restore,
                }),
            )
        })
        .collect::<Map<String, Value>>();
    value["provider_destination"] = json!(config.provider_destination.unwrap_or_default());
    value["policy_metadata"] = Value::Object(metadata);
}

fn generation_hash<'a>(
    config: &DlpConfig,
    signature: Option<&'a SignedGeneration>,
) -> std::borrow::Cow<'a, str> {
    match signature {
        Some(signature) => std::borrow::Cow::Borrowed(&signature.config_hash),
        None => std::borrow::Cow::Owned(config_hash(config)),
    }
}

fn config_hash(config: &DlpConfig) -> String {
    canonical_config_hash(config).0
}

fn canonical_config_hash(config: &DlpConfig) -> (String, usize) {
    if config.sentiel.token.is_none() {
        return hash_json(config);
    }
    let mut public = config.clone();
    public.sentiel.token = None;
    hash_json(&public)
}

fn hash_json(value: &impl Serialize) -> (String, usize) {
    #[derive(Default)]
    struct JsonHash {
        digest: Sha256,
        len: usize,
    }
    impl io::Write for JsonHash {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.digest.update(bytes);
            self.len += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut canonical = JsonHash::default();
    serde_json::to_writer(&mut canonical, value).expect("DLP configuration serializes to JSON");
    let digest = canonical.digest.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    (hex, canonical.len)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[derive(Clone)]
struct DlpEventSink {
    tx: mpsc::Sender<Value>,
    metrics: Arc<Metrics>,
    drops: Arc<AtomicU64>,
    drop_alert_threshold: u64,
}

async fn append_spool(path: &Path, event: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).await?;
    }
    let mut line = serde_json::to_vec(event).map_err(io::Error::other)?;
    line.push(b'\n');
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(&line).await?;
    file.sync_data().await
}

struct SentielDelivery {
    client: reqwest::Client,
    endpoint: String,
    token: Option<String>,
    max_attempts: u32,
    retry_backoff: Duration,
    metrics: Arc<Metrics>,
}

impl SentielDelivery {
    fn new(config: &DlpSentielConfig, metrics: Arc<Metrics>) -> Result<Self, String> {
        let base = config.url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err("dlp.sentiel.enabled requires a non-empty dlp.sentiel.url".to_string());
        }
        let endpoint = if base.ends_with("/api/events") {
            base.to_string()
        } else {
            format!("{base}/api/events")
        };
        let token = resolve_sentiel_token(config)?;
        let timeout = Duration::from_millis(config.timeout_ms.max(1));
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| format!("invalid dlp.sentiel client: {error}"))?;
        Ok(Self {
            client,
            endpoint,
            token,
            max_attempts: config.max_attempts.max(1),
            retry_backoff: Duration::from_millis(config.retry_backoff_ms.max(1)),
            metrics,
        })
    }

    async fn deliver(&self, event: &Value) -> bool {
        for attempt in 1..=self.max_attempts {
            let mut request = self.client.post(&self.endpoint).json(event);
            if let Some(token) = &self.token {
                request = request.bearer_auth(token);
            }
            match request.send().await {
                Ok(response) if response.status().is_success() => {
                    self.metrics.dlp_events_sent_total.inc();
                    return true;
                }
                Ok(response) => {
                    let status = response.status();
                    if !status.is_server_error() || attempt == self.max_attempts {
                        tracing::warn!(
                            status = status.as_u16(),
                            "Sentiel rejected a DLP finding event"
                        );
                        break;
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error.without_url(), attempt, "Sentiel DLP event delivery failed");
                    if attempt == self.max_attempts {
                        break;
                    }
                }
            }
            tokio::time::sleep(self.retry_backoff).await;
        }
        self.metrics.dlp_events_failed_total.inc();
        false
    }

    /// Stream the backlog once, replacing it only after delivery outcomes and
    /// the new file are known. An interrupted replay can retry an acknowledged
    /// event, but must not discard an unacknowledged one.
    async fn replay_spool(&self, path: &Path) -> io::Result<()> {
        let source = match fs::File::open(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if source.metadata().await?.len() == 0 {
            return Ok(());
        }
        let replacement = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut retained = BufWriter::new(options.open(&replacement).await?);
        let result = async {
            let mut source = BufReader::new(source);
            let mut line = Vec::new();
            while source.read_until(b'\n', &mut line).await? != 0 {
                match serde_json::from_slice::<Value>(&line) {
                    Ok(event) => {
                        if !self.deliver(&event).await {
                            retained.write_all(&line).await?;
                            if !line.ends_with(b"\n") {
                                retained.write_all(b"\n").await?;
                            }
                        }
                    }
                    Err(_) => tracing::warn!("skipping malformed Sentiel spool record"),
                }
                line.clear();
            }
            retained.flush().await?;
            retained.get_ref().sync_all().await?;
            drop(retained);
            drop(source);
            fs::rename(&replacement, path).await
        }
        .await;
        if result.is_err() {
            let _ = fs::remove_file(&replacement).await;
        }
        result
    }
}

impl DlpEventSink {
    fn new(config: &DlpSentielConfig, metrics: Arc<Metrics>) -> Result<Self, String> {
        tokio::runtime::Handle::try_current()
            .map_err(|_| "dlp.sentiel requires a Tokio runtime".to_string())?;
        let delivery = SentielDelivery::new(config, Arc::clone(&metrics))?;
        let spool_path = config.spool_path.as_ref().map(std::path::PathBuf::from);
        let (tx, mut rx) = mpsc::channel(config.queue_capacity.max(1));
        tokio::spawn(async move {
            if let Some(path) = &spool_path {
                if let Err(error) = delivery.replay_spool(path).await {
                    tracing::warn!(error = %error, "failed to replay Sentiel DLP spool");
                }
            }
            while let Some(event) = rx.recv().await {
                if !delivery.deliver(&event).await {
                    if let Some(path) = &spool_path {
                        if let Err(error) = append_spool(path, &event).await {
                            tracing::warn!(error = %error, "failed to spool undelivered Sentiel DLP event");
                        }
                    }
                }
            }
        });
        Ok(Self {
            tx,
            metrics,
            drops: Arc::new(AtomicU64::new(0)),
            drop_alert_threshold: config.drop_alert_threshold,
        })
    }

    fn try_send(&self, event: Value) {
        use tokio::sync::mpsc::error::TrySendError;
        match self.tx.try_send(event) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Closed(_)) => {
                self.metrics.dlp_events_dropped_total.inc();
                let dropped = self.drops.fetch_add(1, Ordering::Relaxed) + 1;
                let threshold = self.drop_alert_threshold;
                if threshold > 0 && dropped % threshold == 0 {
                    tracing::error!(
                        dropped,
                        "Sentiel DLP event queue is full or closed; dropping finding events"
                    );
                } else {
                    tracing::warn!(
                        "Sentiel DLP event queue is full or closed; dropping finding event"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics() -> Arc<Metrics> {
        Arc::new(Metrics::new().expect("metrics"))
    }

    fn config() -> DlpConfig {
        serde_json::from_value(json!({
            "mode": "enforce",
            "default_policy": "standard",
            "policies": {
                "standard": {
                    "direction": "both",
                    "on_match": "redact",
                    "rules": {"email": {"action": "redact", "severity": "medium"}}
                }
            },
            "sentiel": {
                "enabled": false,
                "token": "super-secret"
            }
        }))
        .expect("config parses")
    }

    #[test]
    fn hot_update_pushes_history_and_rolls_back() {
        let runtime = DlpRuntime::new(config(), metrics()).expect("runtime");
        let initial = runtime.status_value();
        let first_generation = initial["generation"].as_u64().unwrap();
        let updated = runtime
            .update_engine(|config| {
                config.mode = DlpMode::Monitor;
                Ok(())
            })
            .expect("update");
        assert_eq!(updated["mode"], "monitor");
        assert_eq!(updated["generation"].as_u64(), Some(first_generation + 1));

        let rolled = runtime.rollback(None, |_| None).expect("rollback");
        assert_eq!(rolled["mode"], "enforce");
        assert_eq!(rolled["generation"].as_u64(), Some(first_generation + 2));
        let versions = runtime.versions_value();
        assert!(versions["versions"].as_array().unwrap().len() >= 3);
    }

    fn approval_runtime(config: DlpConfig) -> DlpRuntime {
        use crate::dlp_approval::tests::{APPROVER, PROPOSER, SEED};

        let approval = DlpApprovalConfig::new(PROPOSER, APPROVER, &SEED, "fixture-admin").unwrap();
        DlpRuntime::new_with_approval(config, metrics(), Some(approval)).unwrap()
    }

    fn proposal_id(proposal: &Value) -> Uuid {
        proposal["proposal_id"].as_str().unwrap().parse().unwrap()
    }

    #[test]
    fn commit_attests_the_candidate_and_rejects_replay_and_stale_proposals() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use ring::signature::{ED25519, UnparsedPublicKey};

        use crate::dlp_approval::tests::{APPROVER, PROPOSER};
        use crate::dlp_approval::{APPROVER_PRINCIPAL, PROPOSER_PRINCIPAL};

        let runtime = approval_runtime(config());
        let monitor = |candidate: &mut DlpConfig| {
            candidate.mode = DlpMode::Monitor;
            Ok(())
        };
        assert!(matches!(
            runtime.update_engine(monitor),
            Err(DlpChangeError::ApprovalRequired)
        ));
        assert!(matches!(
            runtime.propose_change(APPROVER, monitor, |_| None),
            Err(DlpChangeError::Unauthorized)
        ));
        let proposal = runtime.propose_change(PROPOSER, monitor, |_| None).unwrap();
        let stale = runtime
            .propose_change(
                PROPOSER,
                |candidate| {
                    candidate.max_scan_bytes /= 2;
                    Ok(())
                },
                |_| None,
            )
            .unwrap();
        let id = proposal_id(&proposal);
        let hash = proposal["candidate_hash"].as_str().unwrap();
        assert!(matches!(
            runtime.approve(PROPOSER, id, hash, |_| None),
            Err(DlpChangeError::Unauthorized)
        ));
        assert_eq!(runtime.snapshot_with_generation().1, 1);
        let status = runtime.approve(APPROVER, id, hash, |_| None).unwrap();
        assert_eq!(status["mode"], "monitor");
        assert_eq!(status["generation"], 2);
        assert_eq!(status["config_hash"], hash);
        let signing = &status["signing"];
        let payload = signing["payload"].as_str().unwrap();
        let public_key = STANDARD
            .decode(signing["public_key"].as_str().unwrap())
            .unwrap();
        let signature = STANDARD
            .decode(signing["signature"].as_str().unwrap())
            .unwrap();
        UnparsedPublicKey::new(&ED25519, public_key)
            .verify(payload.as_bytes(), &signature)
            .unwrap();
        let signed: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(signed["generation"], 2);
        assert_eq!(signed["config_hash"], hash);
        assert_eq!(signed["approval"]["proposal_id"], id.to_string());
        assert_eq!(signed["approval"]["proposer"], PROPOSER_PRINCIPAL);
        assert_eq!(signed["approval"]["approver"], APPROVER_PRINCIPAL);
        for secret in [PROPOSER, APPROVER, "super-secret"] {
            assert!(!status.to_string().contains(secret));
        }
        assert!(matches!(
            runtime.approve(APPROVER, id, hash, |_| None),
            Err(DlpChangeError::PendingNotFound)
        ));
        assert!(matches!(
            runtime.approve(
                APPROVER,
                proposal_id(&stale),
                stale["candidate_hash"].as_str().unwrap(),
                |_| None,
            ),
            Err(DlpChangeError::StaleGeneration)
        ));
        assert_eq!(runtime.snapshot_with_generation().1, 2);
    }

    #[test]
    fn approval_requires_the_exact_candidate_hash_and_consumes_a_mismatch() {
        use crate::dlp_approval::tests::{APPROVER, PROPOSER};

        let runtime = approval_runtime(config());
        let proposal = runtime
            .propose_change(
                PROPOSER,
                |candidate| {
                    candidate.mode = DlpMode::Monitor;
                    Ok(())
                },
                |_| None,
            )
            .unwrap();
        let id = proposal_id(&proposal);
        let current = runtime.status_value();
        assert!(matches!(
            runtime.approve(
                APPROVER,
                id,
                current["config_hash"].as_str().unwrap(),
                |_| None
            ),
            Err(DlpChangeError::CandidateMismatch)
        ));
        assert!(matches!(
            runtime.approve(
                APPROVER,
                id,
                proposal["candidate_hash"].as_str().unwrap(),
                |_| None
            ),
            Err(DlpChangeError::PendingNotFound)
        ));
        assert_eq!(runtime.snapshot_with_generation().1, 1);
    }

    #[test]
    fn rollback_needs_new_approval_and_rejects_tampered_history() {
        use crate::dlp_approval::tests::{APPROVER, PROPOSER};

        let mut monitor = config();
        monitor.mode = DlpMode::Monitor;
        let runtime = approval_runtime(monitor);
        let enforce = |candidate: &mut DlpConfig| {
            candidate.policies.get_mut("standard").unwrap().mode = Some(DlpMode::Enforce);
            Ok(())
        };
        assert!(matches!(
            runtime.update_engine(enforce),
            Err(DlpChangeError::ApprovalRequired)
        ));
        let proposal = runtime.propose_change(PROPOSER, enforce, |_| None).unwrap();
        let status = runtime
            .approve(
                APPROVER,
                proposal_id(&proposal),
                proposal["candidate_hash"].as_str().unwrap(),
                |_| None,
            )
            .unwrap();
        assert_eq!(status["policy_metadata"]["standard"]["mode"], "enforce");
        assert!(matches!(
            runtime.rollback(Some(1), |_| None),
            Err(DlpChangeError::ApprovalRequired)
        ));
        let rollback = runtime
            .propose_rollback(PROPOSER, Some(1), |_| None)
            .unwrap();
        assert_eq!(rollback["base_generation"], 2);
        assert_eq!(rollback["rollback_generation"], 1);
        assert!(matches!(
            runtime.approve(
                APPROVER,
                proposal_id(&rollback),
                rollback["candidate_hash"].as_str().unwrap(),
                |_| Some("fixture key still requires the policy".to_string()),
            ),
            Err(DlpChangeError::KeyPolicyConflict(_))
        ));
        let rollback = runtime
            .propose_rollback(PROPOSER, Some(1), |_| None)
            .unwrap();
        let rolled = runtime
            .approve(
                APPROVER,
                proposal_id(&rollback),
                rollback["candidate_hash"].as_str().unwrap(),
                |_| None,
            )
            .unwrap();
        assert_eq!(rolled["generation"], 3);
        assert_eq!(
            rolled["policy_metadata"]["standard"]["route"][0]["direction"],
            "both"
        );
        let versions = runtime.versions_value();
        assert_eq!(
            versions["versions"][1]["policy_metadata"]["standard"]["mode"],
            "enforce"
        );
        assert_ne!(
            versions["versions"][0]["signing"]["signature"],
            rolled["signing"]["signature"]
        );
        {
            let mut state = runtime.inner.write().unwrap();
            state.history.back_mut().unwrap().config.max_scan_bytes /= 2;
        }
        assert!(matches!(
            runtime.propose_rollback(PROPOSER, Some(2), |_| None),
            Err(DlpChangeError::Integrity)
        ));
        assert_eq!(runtime.snapshot_with_generation().1, 3);
    }

    #[test]
    fn token_file_is_preferred_over_literal_token_and_missing_file_fails_startup() {
        let path =
            std::env::temp_dir().join(format!("miser_sentiel_token_{}.txt", std::process::id()));
        std::fs::write(&path, "file-secret\n").expect("write token file");
        let config = DlpSentielConfig {
            enabled: true,
            url: "http://localhost".to_string(),
            token_env: "MISER_TEST_SENTIEL_ENV_UNSET".to_string(),
            token_file: Some(path.to_string_lossy().into_owned()),
            token: Some("literal-fallback".to_string()),
            timeout_ms: 1_000,
            queue_capacity: 4,
            ..DlpSentielConfig::default()
        };
        assert_eq!(
            resolve_sentiel_token(&config).unwrap().as_deref(),
            Some("file-secret")
        );
        let _ = std::fs::remove_file(&path);
        assert!(resolve_sentiel_token(&config).is_err());
    }

    #[tokio::test]
    async fn spool_replay_retires_only_acknowledged_events() {
        use axum::http::StatusCode;

        let path = std::env::temp_dir().join(format!("miser-spool-{}.jsonl", uuid::Uuid::new_v4()));
        let acknowledged = json!({"session_id": "accepted"});
        let retained = json!({"session_id": "retry-on-restart"});
        append_spool(&path, &acknowledged).await.unwrap();
        append_spool(&path, &retained).await.unwrap();
        let original = fs::read(&path).await.unwrap();

        let (received, mut requests) = mpsc::channel(4);
        let permit = Arc::new(tokio::sync::Notify::new());
        let handler_permit = Arc::clone(&permit);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = DlpSentielConfig {
            url: format!("http://{}", listener.local_addr().unwrap()),
            token_env: String::new(),
            timeout_ms: 2_000,
            max_attempts: 2,
            retry_backoff_ms: 1,
            ..DlpSentielConfig::default()
        };
        let server = tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/api/events",
                axum::routing::post(move |axum::Json(event): axum::Json<Value>| {
                    let received = received.clone();
                    let permit = Arc::clone(&handler_permit);
                    async move {
                        let accept = event["session_id"] == "accepted";
                        received.send(event).await.unwrap();
                        if accept {
                            permit.notified().await;
                            StatusCode::OK
                        } else {
                            StatusCode::SERVICE_UNAVAILABLE
                        }
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        let metrics = metrics();
        let delivery = SentielDelivery::new(&config, Arc::clone(&metrics)).unwrap();
        let replay_path = path.clone();
        let replay = tokio::spawn(async move { delivery.replay_spool(&replay_path).await });
        let deadline = Duration::from_secs(2);
        assert_eq!(
            tokio::time::timeout(deadline, requests.recv())
                .await
                .unwrap(),
            Some(acknowledged)
        );
        assert_eq!(
            fs::read(&path).await.unwrap(),
            original,
            "backlog must survive until acknowledgement"
        );
        permit.notify_one();
        tokio::time::timeout(deadline, replay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let pending = fs::read_to_string(&path).await.unwrap();
        let remaining: Vec<Value> = pending
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(remaining, std::slice::from_ref(&retained));
        assert_eq!(requests.try_recv().unwrap(), retained);
        assert_eq!(requests.try_recv().unwrap(), retained);
        assert!(requests.try_recv().is_err());
        assert_eq!(metrics.dlp_events_sent_total.get(), 1);
        assert_eq!(metrics.dlp_events_failed_total.get(), 1);
        fs::remove_file(path).await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn queue_full_counts_drops_without_blocking() {
        let metrics = metrics();
        let config = DlpSentielConfig {
            enabled: true,
            url: "http://localhost:1".to_string(),
            token_env: "MISER_TEST_SENTIEL_ENV_UNSET".to_string(),
            token_file: None,
            token: None,
            timeout_ms: 50,
            queue_capacity: 1,
            max_attempts: 1,
            retry_backoff_ms: 1,
            spool_path: None,
            drop_alert_threshold: 5,
        };
        let sink = DlpEventSink::new(&config, Arc::clone(&metrics)).unwrap();
        for _ in 0..100 {
            sink.try_send(json!({"source": "miser"}));
        }
        assert_eq!(metrics.dlp_events_dropped_total.get(), 99);
    }

    #[test]
    fn status_masks_the_sentiel_token() {
        let runtime = DlpRuntime::new(config(), metrics()).expect("runtime");
        let status = runtime.status_value();
        assert_eq!(status["sentiel"]["token_configured"], true);
        assert!(!status.to_string().contains("super-secret"));
        assert!(status.get("signing").is_none());
        assert_eq!(status["policy_metadata"]["standard"]["mode"], "enforce");
        assert_eq!(
            status["policy_metadata"]["standard"]["route"][0]["direction"],
            "both"
        );
    }
}
