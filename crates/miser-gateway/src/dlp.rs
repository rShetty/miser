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
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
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

#[derive(Debug)]
pub enum RollbackError {
    Invalid(String),
    KeyPolicyConflict(String),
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

    pub fn rollback(
        &self,
        generation: Option<u64>,
        key_policy_conflict: impl FnOnce(&DlpConfig) -> Option<String>,
    ) -> Result<Value, RollbackError> {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let target = match generation {
            Some(generation) => state
                .history
                .iter()
                .rev()
                .find(|entry| entry.generation == generation)
                .cloned()
                .ok_or_else(|| {
                    RollbackError::Invalid(format!(
                        "no DLP configuration at generation {generation}"
                    ))
                })?,
            None => state.history.back().cloned().ok_or_else(|| {
                RollbackError::Invalid(
                    "no previous DLP configuration is available to roll back to".to_string(),
                )
            })?,
        };
        let mut candidate = target.config;
        if let Some(message) = key_policy_conflict(&candidate) {
            return Err(RollbackError::KeyPolicyConflict(message));
        }
        candidate.sentiel = state.config.sentiel.clone();
        let engine = DlpEngine::compile(&candidate).map_err(RollbackError::Invalid)?;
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
    pub fn emit_findings(
        &self,
        ctx: &DlpEventContext,
        outcome: &Outcome,
        verdict: &str,
        mode: DlpMode,
    ) {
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
                "mode": mode.as_str(),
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
        assert_eq!(
            mask_config(&runtime.config()).sentiel.token.as_deref(),
            Some("[redacted]")
        );
    }
}
