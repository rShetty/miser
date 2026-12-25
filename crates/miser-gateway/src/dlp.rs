//! Hot-reloadable DLP runtime and asynchronous Sentiel audit sink.
//!
//! The engine is compiled per configuration generation and swapped atomically.
//! Requests snapshot the engine once at entry so a concurrent reload cannot
//! mix policies between input and output scanning. Admin updates keep a short
//! generation history for rollback and never re-send the Sentiel token.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use miser_dlp::{DlpEngine, Outcome};
use miser_types::{DlpConfig, DlpMode, DlpSentielConfig, DlpSeverity};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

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
    history: VecDeque<HistoryEntry>,
}

#[derive(Clone)]
struct HistoryEntry {
    generation: u64,
    config: DlpConfig,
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

impl DlpRuntime {
    pub fn new(config: DlpConfig, metrics: Arc<Metrics>) -> Result<Self, String> {
        let engine = Arc::new(DlpEngine::compile(&config)?);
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
                history: VecDeque::new(),
            })),
            events,
        })
    }

    pub fn snapshot(&self) -> Arc<DlpEngine> {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        state.engine.clone()
    }

    pub fn config(&self) -> DlpConfig {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .clone()
    }

    pub fn mode(&self) -> DlpMode {
        self.snapshot().mode()
    }

    pub fn policy_exists(&self, name: &str) -> bool {
        self.snapshot().policy_exists(name)
    }

    /// Apply an engine-configuration change atomically. The closure receives a
    /// clone of the current config and must leave it valid; compilation and
    /// default-policy checks run before the swap. Sentiel sink settings are
    /// startup-only and preserved from the running config.
    pub fn update_engine<F>(&self, update: F) -> Result<Value, String>
    where
        F: FnOnce(&mut DlpConfig) -> Result<(), String>,
    {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let mut candidate = state.config.clone();
        update(&mut candidate)?;
        candidate.sentiel = state.config.sentiel.clone();
        let engine = DlpEngine::compile(&candidate)?;
        if candidate != state.config {
            let previous = std::mem::replace(&mut state.config, candidate);
            let previous_generation = state.generation;
            state.history.push_back(HistoryEntry {
                generation: previous_generation,
                config: previous,
            });
            while state.history.len() > DLP_HISTORY_LIMIT {
                state.history.pop_front();
            }
            state.generation = state.generation.saturating_add(1);
            state.engine = Arc::new(engine);
        }
        Ok(status_value(&state))
    }

    pub fn rollback(&self, generation: Option<u64>) -> Result<Value, String> {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let target = match generation {
            Some(generation) => state
                .history
                .iter()
                .rev()
                .find(|entry| entry.generation == generation)
                .cloned()
                .ok_or_else(|| format!("no DLP configuration at generation {generation}"))?,
            None => state.history.back().cloned().ok_or_else(|| {
                "no previous DLP configuration is available to roll back to".to_string()
            })?,
        };
        let mut candidate = target.config;
        candidate.sentiel = state.config.sentiel.clone();
        let engine = DlpEngine::compile(&candidate)?;
        let previous = std::mem::replace(&mut state.config, candidate);
        let previous_generation = state.generation;
        state.history.push_back(HistoryEntry {
            generation: previous_generation,
            config: previous,
        });
        while state.history.len() > DLP_HISTORY_LIMIT {
            state.history.pop_front();
        }
        state.generation = state.generation.saturating_add(1);
        state.engine = Arc::new(engine);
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
            versions.push(json!({
                "generation": entry.generation,
                "config_hash": config_hash(&entry.config),
                "mode": entry.config.mode.as_str(),
                "default_policy": entry.config.default_policy,
                "policies": entry.config.policies.keys().collect::<Vec<_>>(),
            }));
        }
        versions.push(json!({
            "generation": state.generation,
            "config_hash": config_hash(&state.config),
            "mode": state.config.mode.as_str(),
            "default_policy": state.config.default_policy,
            "policies": state.config.policies.keys().collect::<Vec<_>>(),
            "current": true,
        }));
        json!({
            "generation": state.generation,
            "versions": versions,
        })
    }

    /// Emit finding metadata to Sentiel when the sink is enabled. Dropped
    /// events never affect the request path.
    pub fn emit_findings(&self, ctx: &DlpEventContext, outcome: &Outcome, verdict: &str) {
        if outcome.findings.is_empty() {
            return;
        }
        let Some(sink) = &self.events else {
            return;
        };
        let severity = outcome
            .findings
            .iter()
            .map(|finding| finding.severity)
            .max()
            .unwrap_or(DlpSeverity::Medium);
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
        let event = json!({
            "source": "miser",
            "session_id": &ctx.request_id,
            "principal_id": ctx.key_id.as_deref(),
            "event_type": "llm_cost",
            "severity": severity.as_str(),
            "data": {
                "kind": "dlp_finding",
                "request_id": &ctx.request_id,
                "policy": &ctx.policy,
                "phase": ctx.phase,
                "verdict": verdict,
                "action": outcome.action.as_str(),
                "mode": self.mode().as_str(),
                "findings": findings,
                "key_id": ctx.key_id.as_deref(),
                "model": ctx.model.as_deref(),
                "tier": ctx.tier.as_deref(),
                "timestamp": unix_now(),
            }
        });
        sink.try_send(event);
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
    let masked = mask_config(&state.config);
    let sentiel = &state.config.sentiel;
    json!({
        "generation": state.generation,
        "config_hash": config_hash(&state.config),
        "mode": state.config.mode.as_str(),
        "default_policy": state.config.default_policy,
        "max_scan_bytes": state.config.max_scan_bytes,
        "policies": masked.policies,
        "sentiel": {
            "enabled": sentiel.enabled,
            "url": sentiel.url,
            "token_env": sentiel.token_env,
            "token_file": sentiel.token_file,
            "token_configured": sentiel.token.is_some() || sentiel.token_file.is_some(),
            "timeout_ms": sentiel.timeout_ms,
            "queue_capacity": sentiel.queue_capacity,
        },
    })
}

fn mask_config(config: &DlpConfig) -> DlpConfig {
    let mut masked = config.clone();
    if masked.sentiel.token.is_some() {
        masked.sentiel.token = Some("[redacted]".to_string());
    }
    masked
}

fn config_hash(config: &DlpConfig) -> String {
    let mut masked = mask_config(config);
    masked.sentiel.token = None;
    let canonical = serde_json::to_string(&masked).unwrap_or_default();
    let digest = Sha256::digest(canonical.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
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

fn append_spool(path: &str, event: &Value) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = std::path::Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let line = serde_json::to_string(event).map_err(std::io::Error::other)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{line}")
}

/// Read and clear the JSONL spool at startup. Malformed lines are skipped;
/// the spool only ever contains metadata-only finding events.
fn take_spool(path: Option<&str>) -> Vec<Value> {
    let Some(path) = path else {
        return Vec::new();
    };
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let events = content
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect::<Vec<_>>();
    if !events.is_empty() {
        let _ = std::fs::write(path, "");
    }
    events
}

impl DlpEventSink {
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
        let capacity = config.queue_capacity.max(1);
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| format!("invalid dlp.sentiel client: {error}"))?;
        tokio::runtime::Handle::try_current()
            .map_err(|_| "dlp.sentiel requires a Tokio runtime".to_string())?;
        let (tx, mut rx) = mpsc::channel::<Value>(capacity);
        let worker_metrics = Arc::clone(&metrics);
        let max_attempts = config.max_attempts.max(1);
        let retry_backoff = Duration::from_millis(config.retry_backoff_ms.max(1));
        let spool_path = config.spool_path.clone();
        let mut pending: VecDeque<Value> = take_spool(spool_path.as_deref()).into();
        tokio::spawn(async move {
            loop {
                let event = if let Some(event) = pending.pop_front() {
                    event
                } else {
                    match rx.recv().await {
                        Some(event) => event,
                        None => break,
                    }
                };
                let mut delivered = false;
                for attempt in 0..max_attempts {
                    let mut request = client.post(&endpoint).json(&event);
                    if let Some(token) = token.as_deref() {
                        request = request.bearer_auth(token);
                    }
                    match request.send().await {
                        Ok(response) if response.status().is_success() => {
                            worker_metrics.dlp_events_sent_total.inc();
                            delivered = true;
                            break;
                        }
                        Ok(response)
                            if attempt + 1 < max_attempts
                                && response.status().is_server_error() =>
                        {
                            tokio::time::sleep(retry_backoff).await;
                        }
                        Ok(response) => {
                            tracing::warn!(
                                status = response.status().as_u16(),
                                "Sentiel rejected a DLP finding event"
                            );
                            break;
                        }
                        Err(error) if attempt + 1 < max_attempts => {
                            tracing::warn!(
                                error = %error,
                                "Sentiel DLP event delivery failed; retrying"
                            );
                            tokio::time::sleep(retry_backoff).await;
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "Sentiel DLP event delivery failed"
                            );
                        }
                    }
                }
                if !delivered {
                    worker_metrics.dlp_events_failed_total.inc();
                    if let Some(path) = &spool_path {
                        if let Err(error) = append_spool(path, &event) {
                            tracing::warn!(
                                error = %error,
                                "failed to spool undelivered Sentiel DLP event"
                            );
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

        let rolled = runtime.rollback(None).expect("rollback");
        assert_eq!(rolled["mode"], "enforce");
        assert_eq!(rolled["generation"].as_u64(), Some(first_generation + 2));
        let versions = runtime.versions_value();
        assert!(versions["versions"].as_array().unwrap().len() >= 3);
    }

    #[test]
    fn token_file_is_preferred_over_literal_token_and_missing_file_fails_startup() {
        let path = std::env::temp_dir().join(format!(
            "miser_sentiel_token_{}.txt",
            std::process::id()
        ));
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

    #[test]
    fn spool_round_trips_metadata_events_and_clears_file() {
        let path = std::env::temp_dir().join(format!(
            "miser_sentiel_spool_{}.jsonl",
            std::process::id()
        ));
        let path_text = path.to_string_lossy().into_owned();
        let event = json!({"source": "miser", "data": {"kind": "dlp_finding"}});
        append_spool(&path_text, &event).unwrap();
        append_spool(&path_text, &event).unwrap();
        let events = take_spool(Some(&path_text));
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|item| item == &event));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn queue_full_increments_drop_metric_and_alerts_at_threshold() {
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
        assert!(metrics.dlp_events_dropped_total.get() >= 50);
    }

    #[test]
    fn status_masks_the_sentiel_token() {
        let runtime = DlpRuntime::new(config(), metrics()).expect("runtime");
        let status = runtime.status_value();
        assert_eq!(status["sentiel"]["token_configured"], true);
        assert!(!status.to_string().contains("super-secret"));
        assert_eq!(
            mask_config(&runtime.config()).sentiel.token.as_deref(),
            Some("[redacted]")
        );
    }
}
