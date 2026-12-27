mod accounting;
mod auth;
mod cache;
mod catalog;
mod dlp;
mod dlp_approval;
mod dlp_cpu;
mod dlp_nlp;
mod dlp_pdf;
mod judge;
mod judge_runtime;
mod metrics;
#[cfg(test)]
mod properties;
#[cfg(test)]
mod properties_support;
mod request_auth;
mod request_controls;
mod request_limits;
mod semantic_cache;
mod session;
mod usage;
mod validate;

use axum::{
    Extension, Json, Router,
    error_handling::HandleErrorLayer,
    extract::{Path, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use clap::Parser;
use dlp::{DlpChangeError, DlpEventContext, DlpRuntime};
use miser_classifier::{ClassifierBackend, create_classifier};
use miser_dlp::{DlpEngine, DlpError, NlpField, NlpFindings, NlpPlan, Outcome, PdfScope};
use miser_policy::PolicyEngine;
use miser_policy::quality::{QualityScore, deterministic_quality};
use miser_provider::{
    Provider, ProviderConfig, ProviderError, read_response_bytes, safe_response_headers,
};
use miser_types::{
    ChatCompletionRequest, ComplexityTier, DlpConfig, DlpDestination, DlpDirection, DlpMode,
    DlpPolicyConfig, GatewayConfig,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tower::{ServiceBuilder, timeout::TimeoutLayer};
use tower_http::{catch_panic::CatchPanicLayer, trace::TraceLayer};
use uuid::Uuid;
use validate::validate_config;

/// Default cap on in-flight requests when `concurrency_limit` is absent
/// from the config.
const DEFAULT_CONCURRENCY_LIMIT: usize = 64;
/// Default per-request timeout when `request_timeout_ms` is absent from
/// the config.
///
/// Regression guard: 30s 408'd legitimate non-streaming completions.
/// Measured hard-tier generations ran 8-30s upstream alone, before
/// classification and the quality judge add their latency, so real
/// traffic routinely crossed 30s and died with
/// `{"error":{"message":"request timed out"}}`. LLM latencies justify
/// minutes, not seconds; operators can still lower it per deployment.
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 300_000;

/// Ledger key id used to attribute completions authenticated by the shared
/// admin key, so that spend shows up in usage reporting instead of vanishing.
const ADMIN_KEY_ATTRIBUTION_ID: &str = "key_admin";

#[derive(Parser, Debug)]
struct Args {
    #[arg(long, default_value = "config/miser.toml")]
    config: String,
}

#[derive(Clone)]
struct AppState {
    config: GatewayConfig,
    config_path: Option<std::path::PathBuf>,
    classifier: Arc<dyn ClassifierBackend>,
    dlp: Arc<DlpRuntime>,
    dlp_cpu: dlp_cpu::ScanPool,
    dlp_nlp: Option<dlp_nlp::LocalAnalyzer>,
    dlp_pdf: dlp_pdf::LocalPdf,
    // Serializes key-policy assignments with policy mutations. Request auth
    // and the engine snapshot take a short read guard for a coherent pair.
    dlp_bindings: Arc<std::sync::RwLock<()>>,
    policy: PolicyEngine,
    provider: Provider,
    cache: Arc<cache::ResponseCache>,
    session: Arc<session::SessionTracker>,
    auth: Arc<auth::AuthManager>,
    auth_attempts: Arc<request_auth::AttemptLimit>,
    metrics_key: Option<String>,
    quotas: Arc<auth::QuotaEnforcer>,
    usage: Arc<usage::UsageLedger>,
    metrics: Arc<metrics::Metrics>,
    audit: Arc<auth::AuditLog>,
    catalog: Arc<catalog::CatalogRouter>,
    semantic_cache: Arc<semantic_cache::SemanticCache>,
    quality_judge: Option<judge::QualityJudge>,
    admin_key: String,
}

/// The gateway's per-request deadline, from `request_timeout_ms` or the
/// checked-in default.
///
/// Single source of truth: the axum `TimeoutLayer` and the provider HTTP client
/// both derive from this, so the transport gives up at the same point the
/// request layer does. Previously the client had no timeout at all, leaving
/// callers outside the request stack -- notably the spawned startup catalog
/// refresh -- able to wait on a hung upstream indefinitely.
fn request_timeout(config: &GatewayConfig) -> Duration {
    Duration::from_millis(
        config
            .extra
            .get("request_timeout_ms")
            .and_then(Value::as_u64)
            .filter(|timeout| *timeout > 0)
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS),
    )
}

/// Build the upstream provider's config, including the transport timeout.
///
/// `provider_preferences` is applied by the caller, which can propagate a
/// serialisation failure.
fn provider_client_config(config: &GatewayConfig, api_key: &str) -> ProviderConfig {
    let deadline_ms = request_timeout(config).as_millis() as u64;
    ProviderConfig {
        base_url: config.provider.base_url.clone(),
        api_key: Some(api_key.to_owned()),
        // Rounded *up*, and never zero. `as_secs` would floor instead, which
        // makes the transport give up before the request layer does -- and for
        // a sub-second deadline, flooring to 0 is worse still: reqwest reads a
        // zero timeout as "fail immediately", so every request would error.
        timeout_seconds: Some(deadline_ms.div_ceil(1000).max(1)),
        ..Default::default()
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let json_logs = std::env::var("RUST_LOG_FORMAT").as_deref() == Ok("json");
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env());
    if json_logs {
        subscriber.json().init();
    } else {
        subscriber.init();
    }
    let args = Args::parse();
    let config: GatewayConfig = toml::from_str(&tokio::fs::read_to_string(&args.config).await?)?;
    validate_config(&config).map_err(|error| anyhow::anyhow!("{error}"))?;
    let config_path = std::path::PathBuf::from(&args.config);
    let api_key = std::env::var(
        config
            .provider
            .extra
            .get("api_key_env")
            .and_then(Value::as_str)
            .unwrap_or("OPENROUTER_API_KEY"),
    )
    .unwrap_or_else(|_| config.provider.api_key.clone());
    if api_key.is_empty() {
        anyhow::bail!("provider API key is required");
    }
    let mut provider_config = provider_client_config(&config, &api_key);
    provider_config.provider_preferences = config
        .provider
        .provider_preferences
        .as_ref()
        .map(serde_json::to_value)
        .transpose()?;
    let mut admin_key = std::env::var("MISER_ADMIN_KEY").unwrap_or_else(|_| {
        config
            .extra
            .get("admin_key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    });
    if admin_key.trim().is_empty() {
        admin_key.clear();
    } else if admin_key.trim().len() < request_auth::MIN_OPERATOR_KEY_BYTES {
        anyhow::bail!(
            "the configured gateway admin key must be at least {} bytes",
            request_auth::MIN_OPERATOR_KEY_BYTES
        );
    }
    let metrics_key = std::env::var("MISER_METRICS_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty());
    if metrics_key
        .as_ref()
        .is_some_and(|key| key.trim().len() < request_auth::MIN_OPERATOR_KEY_BYTES)
    {
        anyhow::bail!(
            "MISER_METRICS_KEY must be at least {} bytes",
            request_auth::MIN_OPERATOR_KEY_BYTES
        );
    }
    let auth_path =
        std::env::var("MISER_KEYS_FILE").unwrap_or_else(|_| "/etc/miser/keys.json".to_string());
    let auth = auth::AuthManager::new(std::path::PathBuf::from(&auth_path)).map_err(|error| {
        anyhow::anyhow!("failed to load the API key store at {auth_path}: {error}")
    })?;
    if admin_key.is_empty() && !auth.has_usable_keys()? {
        anyhow::bail!(
            "gateway authentication is required: set MISER_ADMIN_KEY or load an active, unexpired client key with MISER_KEYS_FILE"
        );
    }
    if !accounting::has_prices(&config)
        && auth
            .list_keys()?
            .iter()
            .any(|key| key.active && key.monthly_budget_usd.is_some())
    {
        tracing::warn!(
            "budgeted API keys cannot use unpriced routes; configure model_prices or price_per_1k_usd"
        );
    }
    let (classifier_config, quality_judge) =
        judge_runtime::configure(&config, std::env::var("JEV_API_KEY").ok().as_deref())?;
    let metrics = Arc::new(metrics::Metrics::new()?);
    let approval =
        dlp_approval::DlpApprovalConfig::from_env(&admin_key).map_err(anyhow::Error::msg)?;
    let dlp = Arc::new(
        DlpRuntime::new_with_approval(config.dlp.clone(), Arc::clone(&metrics), approval)
            .map_err(anyhow::Error::msg)?,
    );
    let state = AppState {
        config_path: Some(config_path),
        classifier: create_classifier(classifier_config)?,
        dlp,
        dlp_cpu: dlp_cpu::ScanPool::new(Arc::clone(&metrics)),
        dlp_nlp: dlp_nlp::LocalAnalyzer::from_env()?,
        dlp_pdf: dlp_pdf::LocalPdf::from_env()?,
        dlp_bindings: Default::default(),
        policy: PolicyEngine::new(config.clone()),
        provider: Provider::new(provider_config)?,
        cache: Arc::new(cache::ResponseCache::new(config.cache.max_entries, 300)),
        session: Arc::new(session::SessionTracker::new(
            config.session.max_entries,
            config.session.ttl_seconds,
        )),
        auth: Arc::new(auth),
        auth_attempts: Default::default(),
        metrics_key,
        quotas: Arc::new(auth::QuotaEnforcer::new()),
        usage: Arc::new(usage::UsageLedger::new(std::path::PathBuf::from(
            std::env::var("MISER_USAGE_FILE")
                .unwrap_or_else(|_| "/var/lib/miser/usage.jsonl".to_string()),
        ))),
        metrics,
        audit: Arc::new(auth::AuditLog::new(std::path::PathBuf::from(
            std::env::var("MISER_AUDIT_FILE")
                .unwrap_or_else(|_| "/var/lib/miser/audit.jsonl".to_string()),
        ))),
        catalog: Arc::new(catalog::CatalogRouter::load_or_seed(&config)),
        semantic_cache: Arc::new(semantic_cache::SemanticCache::new(
            config.cache.max_entries,
            300,
            config.cache.semantic_candidate_threshold,
        )),
        quality_judge,
        admin_key,
        config,
    };
    if state.catalog.enabled() && state.config.routing.refresh_on_start {
        let refresh_state = state.clone();
        tokio::spawn(async move {
            match refresh_state
                .catalog
                .refresh(&refresh_state.provider, &refresh_state.config.routing)
                .await
            {
                Ok(_) => tracing::info!("catalog refreshed at startup"),
                Err(error) => tracing::warn!(
                    error = %error,
                    "startup catalog refresh failed; persisted or seeded pins in use"
                ),
            }
        });
    }
    let address = format!("{}:{}", state.config.host, state.config.port);
    let app = build_router(state);
    let listener = TcpListener::bind(&address).await?;
    let bound_address = listener.local_addr()?;
    tracing::info!(address = %bound_address, "miser gateway listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    tracing::info!("miser gateway shutdown complete");
    Ok(())
}

/// Resolves when SIGTERM or SIGINT is received so `with_graceful_shutdown`
/// can stop accepting connections and drain in-flight requests.
#[cfg(unix)]
async fn shutdown_signal() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to install SIGTERM handler");
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .expect("failed to install SIGINT handler");
    wait_for_shutdown_signal(&mut terminate, &mut interrupt).await;
}

#[cfg(unix)]
async fn wait_for_shutdown_signal(
    terminate: &mut tokio::signal::unix::Signal,
    interrupt: &mut tokio::signal::unix::Signal,
) {
    tokio::select! {
        _ = terminate.recv() => {
            tracing::info!(signal = "SIGTERM", "shutdown signal received, draining in-flight requests");
        }
        _ = interrupt.recv() => {
            tracing::info!(signal = "SIGINT", "shutdown signal received, draining in-flight requests");
        }
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!(
        signal = "SIGINT",
        "shutdown signal received, draining in-flight requests"
    );
}

impl AppState {
    fn record_nlp_batch(&self, direction: &str, result: &str) {
        self.metrics
            .dlp_nlp_batches_total
            .with_label_values(&[direction, result])
            .inc();
    }

    async fn nlp_annotations(
        &self,
        fields: Vec<NlpField>,
        direction: &str,
        reserved: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Option<NlpFindings> {
        if fields.is_empty() {
            return None;
        }
        let result = match (&self.dlp_nlp, reserved) {
            (Some(analyzer), Some(_permit)) => analyzer.analyze_reserved(&fields).await,
            (Some(analyzer), None) => analyzer.analyze(&fields).await,
            (None, _) => Err(DlpError::NlpUnavailable),
        };
        self.record_nlp_batch(direction, if result.is_ok() { "ok" } else { "unavailable" });
        result.ok()
    }

    async fn inspect_input_pdfs(
        self: &Arc<Self>,
        engine: &Arc<DlpEngine>,
        destination: DlpDestination,
        context: &DlpEventContext,
        body: &Value,
    ) -> Result<DlpVerdict, PdfRequestError> {
        let policy = &context.policy;
        let text_plan = engine.pdf_plan(policy, destination, PdfScope::All);
        if text_plan == NlpPlan::Disabled {
            return Ok(DlpVerdict::Clean);
        }
        let ocr_plan = engine.pdf_plan(policy, destination, PdfScope::Ocr);
        let plan = dlp_pdf::PdfWorkPlan {
            text_required: text_plan == NlpPlan::Required,
            text_only_required: ocr_plan != NlpPlan::Disabled
                && engine.pdf_plan(policy, destination, PdfScope::TextOnly) == NlpPlan::Required,
            ocr_enabled: ocr_plan != NlpPlan::Disabled,
            ocr_required: ocr_plan == NlpPlan::Required,
        };
        let batch = self
            .dlp_pdf
            .extract(body, plan, engine.max_scan_bytes())
            .await;
        let record = |outcome: &Outcome| {
            let verdict = DlpVerdict::from_outcome(outcome);
            record_dlp_outcome_metrics(self, policy, "input", outcome);
            self.dlp.emit_findings(
                context,
                outcome,
                verdict.as_str(),
                engine.policy_mode(policy),
            );
            verdict
        };
        let mut verdict = DlpVerdict::Clean;
        for failure in batch.failures {
            let outcome =
                engine.pdf_inspection_failure(policy, destination, failure.scope, &failure.field);
            verdict = verdict.merge(record(&outcome));
            if outcome.is_blocked() {
                return Err(PdfRequestError::Extract(failure.error));
            }
        }
        let mut combined: Option<Outcome> = None;
        let mut requires_redaction = false;
        for (scope, mut fields) in [
            (PdfScope::All, batch.fields),
            (PdfScope::Ocr, batch.ocr_fields),
        ] {
            if fields.is_empty() {
                continue;
            }
            let inspect_engine = Arc::clone(engine);
            let inspect_policy = policy.clone();
            let state = Arc::clone(self);
            let inspected = self
                .dlp_cpu
                .run(move || {
                    let fields_for_nlp =
                        inspect_engine.pdf_nlp_fields(&inspect_policy, destination, scope, &fields);
                    let annotations = tokio::runtime::Handle::current()
                        .block_on(state.nlp_annotations(fields_for_nlp, "input", None));
                    inspect_engine.inspect_pdf_fields(
                        &inspect_policy,
                        destination,
                        scope,
                        &mut fields,
                        annotations.as_ref(),
                    )
                })
                .await;
            let (outcome, redaction_required) = match inspected {
                Ok(result) => result,
                Err(error) => {
                    let failure = engine.pdf_inspection_failure(
                        policy,
                        destination,
                        scope,
                        "messages.*.content.*.file.pdf",
                    );
                    verdict = verdict.merge(record(&failure));
                    if failure.is_blocked() {
                        return Err(PdfRequestError::Scan(error));
                    }
                    continue;
                }
            };
            let explicit_block = outcome.is_blocked() && !redaction_required;
            if let Some(combined) = &mut combined {
                if outcome.action.rank() > combined.action.rank() {
                    combined.action = outcome.action;
                }
                combined.findings.extend(outcome.findings);
                combined.shadow.extend(outcome.shadow);
            } else {
                combined = Some(outcome);
            }
            if explicit_block {
                requires_redaction = false;
                break;
            }
            requires_redaction |= redaction_required;
        }
        if let Some(outcome) = combined {
            verdict = verdict.merge(record(&outcome));
            if outcome.is_blocked() {
                return Err(PdfRequestError::Finding {
                    redaction_required: requires_redaction,
                });
            }
        }
        Ok(verdict)
    }

    /// Feeds the upstream outcome back into the catalog router. Transport
    /// errors (`None`) and 5xx/429 responses count as provider failures;
    /// client errors (4xx) are the caller's fault and never trigger
    /// failover; 2xx resets the failure counter. A promoted failover model
    /// is sticky until restart or the next catalog refresh.
    fn report_upstream_outcome(
        &self,
        tier: ComplexityTier,
        model: &str,
        status: Option<axum::http::StatusCode>,
    ) {
        if !self.catalog.enabled() {
            return;
        }
        if matches!(status, Some(status) if status.is_success()) {
            self.catalog.report_success(tier, model);
            return;
        }
        let is_provider_failure = match status {
            None => true,
            Some(status) => status.is_server_error() || status.as_u16() == 429,
        };
        if !is_provider_failure {
            return;
        }
        let threshold = self.config.routing.failover_threshold;
        if let Some(new_model) = self.catalog.report_failure(tier, model, threshold) {
            self.metrics.catalog_failovers_total.inc();
            tracing::warn!(
                tier = %format_tier(tier),
                new_model = %new_model,
                threshold,
                "upstream provider failures exceeded threshold; failing over to next catalog candidate"
            );
        }
    }

    async fn forward_completion(
        &self,
        body: Value,
        tier: ComplexityTier,
        model: &str,
        key: Option<&auth::ApiKey>,
        estimate: accounting::Estimate,
    ) -> Result<(reqwest::Response, Option<BudgetReservation>), (StatusCode, Json<Value>)> {
        let projected = estimate.projected_cost();
        if projected.is_none() && key.is_some_and(|key| key.monthly_budget_usd.is_some()) {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": {
                    "code": "budget_pricing_unavailable", "message": "no price configured for the selected model"
                }})),
            ));
        }
        let reservation = if let Some(key) = key.filter(|_| accounting::has_prices(&self.config)) {
            let amount = projected.unwrap_or_default();
            let window = self
                .quotas
                .reserve_spend(&key.id, key.monthly_budget_usd, amount)
                .ok_or_else(|| {
                    auth::json_error(
                        "monthly budget exhausted for this API key",
                        StatusCode::PAYMENT_REQUIRED,
                    )
                })?;
            Some(BudgetReservation { window, amount })
        } else {
            None
        };
        match self.provider.forward(body, None).await {
            Ok(response) if response.status().is_success() => Ok((response, reservation)),
            Ok(response) => {
                self.settle_budget(key, reservation, 0.0);
                self.metrics.upstream_errors_total.inc();
                self.report_upstream_outcome(tier, model, Some(response.status()));
                Ok((response, None))
            }
            Err(error) => {
                self.settle_budget(key, reservation, 0.0);
                self.metrics.upstream_errors_total.inc();
                self.report_upstream_outcome(tier, model, None);
                Err(internal(error))
            }
        }
    }

    fn settle_budget(
        &self,
        key: Option<&auth::ApiKey>,
        reservation: Option<BudgetReservation>,
        cost_usd: f64,
    ) {
        if let (Some(key), Some(reserved)) = (key, reservation) {
            self.quotas
                .adjust_spend(&key.id, cost_usd - reserved.amount, reserved.window);
        }
    }

    async fn read_completion(
        &self,
        response: reqwest::Response,
        tier: ComplexityTier,
        model: &str,
        dlp_limit: Option<usize>,
    ) -> Result<bytes::Bytes, (StatusCode, Json<Value>)> {
        let status = response.status();
        let limit = dlp_limit
            .unwrap_or(usize::MAX)
            .min(self.config.max_buffered_response_bytes);
        match read_response_bytes(response, limit).await {
            Ok(body) => {
                self.report_upstream_outcome(tier, model, Some(status));
                Ok(bytes::Bytes::from(body))
            }
            Err(ProviderError::ResponseTooLarge { .. }) if dlp_limit == Some(limit) => {
                Err(dlp_error_response(DlpError::TooLarge))
            }
            Err(error) => {
                self.metrics.upstream_errors_total.inc();
                self.report_upstream_outcome(tier, model, None);
                Err(upstream_read_error(error))
            }
        }
    }

    async fn score_completion(
        &self,
        request: &ChatCompletionRequest,
        classification: &miser_types::ClassificationResult,
        payload: &[u8],
        allow_remote_judge: bool,
        judge: &mut judge_runtime::RequestJudge<'_>,
    ) -> QualityScore {
        let body = serde_json::from_slice::<Value>(payload).unwrap_or(Value::Null);
        let message = &body["choices"][0]["message"];
        let content = message["content"].as_str().unwrap_or_default();
        // Tool-only or empty turns have no prose for the judge to score.
        if allow_remote_judge && !content.trim().is_empty() {
            if let Some(score) = judge
                .evaluate("quality", |judge| {
                    judge.score_query(&judge::last_user_text(request), content)
                })
                .await
            {
                return QualityScore {
                    score,
                    passed: score >= self.config.quality.minimum_score,
                    reason: "jev-judge",
                };
            }
        }
        deterministic_quality(request, &body, classification, &self.config.quality)
    }

    /// Resolve the acting admin identity for audit records: the admin key
    /// id when the caller presented a valid key, else the shared admin key
    /// fingerprint.
    fn admin_actor(&self, headers: &axum::http::HeaderMap) -> String {
        if let Some(bearer) = auth::extract_bearer(headers) {
            if let Ok(key) = self.auth.validate(bearer) {
                return format!("key:{}", key.id);
            }
            if auth::admin_auth(headers, &self.admin_key) && !self.admin_key.is_empty() {
                return "admin-key".to_string();
            }
        }
        "unknown".to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DlpVerdict {
    Clean,
    Queued,
    Skipped,
    Tagged,
    Redacted,
    Blocked,
}

impl DlpVerdict {
    fn as_str(self) -> &'static str {
        match self {
            DlpVerdict::Clean => "clean",
            DlpVerdict::Queued => "queued",
            DlpVerdict::Skipped => "skipped",
            DlpVerdict::Tagged => "tagged",
            DlpVerdict::Redacted => "redacted",
            DlpVerdict::Blocked => "blocked",
        }
    }

    fn rank(self) -> u8 {
        match self {
            DlpVerdict::Clean => 0,
            DlpVerdict::Queued | DlpVerdict::Skipped => 1,
            DlpVerdict::Tagged => 2,
            DlpVerdict::Redacted => 3,
            DlpVerdict::Blocked => 4,
        }
    }

    fn merge(self, other: DlpVerdict) -> DlpVerdict {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }

    fn from_outcome(outcome: &Outcome) -> DlpVerdict {
        if outcome.is_blocked() {
            DlpVerdict::Blocked
        } else if outcome.is_redacted() {
            DlpVerdict::Redacted
        } else if !outcome.is_clean() {
            DlpVerdict::Tagged
        } else {
            DlpVerdict::Clean
        }
    }
}

fn resolve_dlp_policy(engine: &DlpEngine, key: Option<&auth::ApiKey>) -> String {
    key.and_then(|key| key.dlp_policy.as_deref())
        .filter(|policy| !policy.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| engine.default_policy().to_string())
}

fn dlp_error_response(error: DlpError) -> (StatusCode, Json<Value>) {
    match error {
        DlpError::UnknownPolicy(name) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": {
                "message": format!("dlp_unknown_policy: {name}"),
                "code": "dlp_unknown_policy"
            }})),
        ),
        DlpError::TooLarge | DlpError::WorkLimit => (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": {
                "message": "dlp_scan_limit_exceeded: content exceeds the DLP scan limit",
                "code": "dlp_scan_limit_exceeded"
            }})),
        ),
        DlpError::MalformedStream => dlp_uninspectable_output(),
        DlpError::ScanUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                json!({"error":{"code":"dlp_scan_unavailable","message":"Required local DLP scanning is unavailable"}}),
            ),
        ),
        DlpError::NlpUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                json!({"error":{"code":"dlp_nlp_unavailable", "message":"Required local DLP analysis is unavailable"}}),
            ),
        ),
        DlpError::RestoreFailed => (
            StatusCode::FORBIDDEN,
            Json(
                json!({"error":{"code":"dlp_restore_failed", "message":"DLP restoration failed"}}),
            ),
        ),
    }
}

fn dlp_uninspectable_output() -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({"error": {
            "message": "dlp_scan_failed: upstream output could not be parsed for DLP inspection",
            "code": "dlp_scan_failed"
        }})),
    )
}

fn dlp_blocked_response() -> Response {
    dlp_blocked_with(
        "dlp_blocked",
        "dlp_blocked: request blocked by data-loss-prevention policy",
    )
}

fn dlp_blocked_output_response() -> Response {
    dlp_blocked_with(
        "dlp_blocked_output",
        "dlp_blocked_output: model output blocked by data-loss-prevention policy",
    )
}

fn record_dlp_outcome_metrics(state: &AppState, policy: &str, direction: &str, outcome: &Outcome) {
    if !outcome.is_clean() {
        state
            .metrics
            .dlp_findings_total
            .inc_by(outcome.findings.len() as u64);
    }
    for shadow in &outcome.shadow {
        for finding in &shadow.findings {
            state
                .metrics
                .dlp_shadow_findings_total
                .with_label_values(&[&finding.rule, &shadow.policy, direction])
                .inc();
        }
    }
    let action = outcome.action.as_str();
    for finding in &outcome.findings {
        state
            .metrics
            .dlp_findings_labeled_total
            .with_label_values(&[finding.rule.as_str(), policy, direction, action])
            .inc();
    }
    if outcome.changed {
        state.metrics.dlp_redactions_total.inc();
        state
            .metrics
            .dlp_redactions_labeled_total
            .with_label_values(&[policy, direction, action])
            .inc();
    }
    if outcome.is_blocked() {
        state.metrics.dlp_blocked_total.inc();
        state
            .metrics
            .dlp_blocked_labeled_total
            .with_label_values(&[policy, direction, action])
            .inc();
    }
}

enum PdfRequestError {
    Extract(dlp_pdf::PdfError),
    Scan(DlpError),
    Finding { redaction_required: bool },
}

impl IntoResponse for PdfRequestError {
    fn into_response(self) -> Response {
        match self {
            Self::Extract(error) => {
                let (status, code, message) = error.status_code();
                (
                    status,
                    [("x-miser-dlp", "blocked")],
                    Json(json!({"error": {"message": message, "code": code}})),
                )
                    .into_response()
            }
            Self::Scan(error) => {
                let (status, body) = dlp_error_response(error);
                (status, [("x-miser-dlp", "blocked")], body).into_response()
            }
            Self::Finding {
                redaction_required: true,
            } => dlp_blocked_with(
                "dlp_pdf_redaction_unsupported",
                "PDF blocked: the policy requires redaction and PDF rewriting is unsupported",
            ),
            Self::Finding {
                redaction_required: false,
            } => dlp_blocked_response(),
        }
    }
}

fn dlp_blocked_with(code: &'static str, message: &'static str) -> Response {
    let mut response = (
        StatusCode::FORBIDDEN,
        Json(json!({"error": {"message": message, "code": code}})),
    )
        .into_response();
    response
        .headers_mut()
        .insert("x-miser-dlp", HeaderValue::from_static("blocked"));
    response
}

async fn before_vault_expiry<T>(
    deadline: Option<tokio::time::Instant>,
    future: impl Future<Output = T>,
) -> Result<T, (StatusCode, Json<Value>)> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, future)
            .await
            .map_err(|_| dlp_error_response(DlpError::RestoreFailed)),
        None => Ok(future.await),
    }
}

async fn cacheable_dlp_payload(
    state: &Arc<AppState>,
    engine: &Arc<DlpEngine>,
    policy: &str,
    origin: DlpDestination,
    payload: &bytes::Bytes,
) -> Option<bytes::Bytes> {
    if !engine.needs_cache_sanitization(policy, origin) {
        return Some(payload.clone());
    }
    let (body, outcome) = dlp_cpu::inspect_json_response(
        state,
        engine,
        policy,
        DlpDestination::Cache,
        payload.clone(),
    )
    .await
    .ok()?;
    (!outcome.is_blocked()).then_some(body)
}

struct DlpScan {
    payload: bytes::Bytes,
    blocked: bool,
}

async fn scan_response_payload(
    state: &Arc<AppState>,
    engine: &Arc<DlpEngine>,
    destination: DlpDestination,
    payload: &bytes::Bytes,
    verdict: &mut DlpVerdict,
    ctx: &DlpEventContext,
) -> Result<DlpScan, (StatusCode, Json<Value>)> {
    let policy = &ctx.policy;
    if !engine.has_output_rules_for(policy, destination) {
        return Ok(DlpScan {
            payload: payload.clone(),
            blocked: false,
        });
    }
    let (scanned, outcome) =
        match dlp_cpu::inspect_json_response(state, engine, policy, destination, payload.clone())
            .await
        {
            Ok(result) => result,
            Err(DlpError::MalformedStream | DlpError::ScanUnavailable)
                if !engine.enforces_output_for(policy, destination) =>
            {
                return Ok(DlpScan {
                    payload: payload.clone(),
                    blocked: false,
                });
            }
            Err(error) => return Err(dlp_error_response(error)),
        };
    let output_verdict = DlpVerdict::from_outcome(&outcome);
    *verdict = verdict.merge(output_verdict);
    record_dlp_outcome_metrics(state, policy, ctx.phase, &outcome);
    state.dlp.emit_findings(
        ctx,
        &outcome,
        output_verdict.as_str(),
        engine.policy_mode(policy),
    );
    Ok(DlpScan {
        payload: scanned,
        blocked: outcome.is_blocked(),
    })
}

fn build_router(state: AppState) -> Router {
    let concurrency_limit = state
        .config
        .extra
        .get("concurrency_limit")
        .and_then(Value::as_u64)
        .and_then(|limit| usize::try_from(limit).ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT_CONCURRENCY_LIMIT)
        .min(tokio::sync::Semaphore::MAX_PERMITS);
    let request_timeout = request_timeout(&state.config);
    let limits = Arc::new(request_limits::RequestLimits::new(
        concurrency_limit,
        state.config.max_streams_per_key,
    ));
    let state = Arc::new(state);
    use request_auth::Access;
    let protect = |routes: Router<Arc<AppState>>, access| {
        routes.route_layer(axum::middleware::from_fn_with_state(
            (Arc::clone(&state), access, Arc::clone(&limits)),
            request_auth::require,
        ))
    };
    let admin = Router::new()
        .route("/admin/keys", post(create_key).get(list_keys))
        .route(
            "/admin/keys/{id}",
            get(get_key).patch(update_key).delete(delete_key),
        )
        .route("/admin/audit/verify", get(verify_audit))
        .route("/admin/keys/{id}/rotate", post(rotate_key))
        .route("/admin/usage/summary", get(usage_summary))
        .route("/admin/usage/keys/{id}", get(usage_key_detail))
        .route("/admin/usage/clients", get(usage_clients))
        .route("/admin/catalog", get(catalog_status))
        .route("/admin/catalog/refresh", post(refresh_catalog))
        .route("/admin/dlp", get(get_dlp).put(replace_dlp).patch(patch_dlp))
        .route(
            "/admin/dlp/policies/{name}",
            get(get_dlp_policy)
                .put(put_dlp_policy)
                .delete(delete_dlp_policy),
        )
        .route("/admin/dlp/reload", post(reload_dlp))
        .route("/admin/dlp/rollback", post(rollback_dlp))
        .route("/admin/dlp/versions", get(list_dlp_versions))
        .route("/admin/dlp/simulate", post(simulate_dlp));
    let dlp_proposals = Router::new()
        .route("/admin/dlp/proposals", post(propose_dlp))
        .route("/admin/dlp/proposals/rollback", post(propose_dlp_rollback));
    let dlp_approvals = Router::new()
        .route("/admin/dlp/proposals/{id}", get(preview_dlp_proposal))
        .route("/admin/dlp/proposals/{id}/approve", post(approve_dlp));
    Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .merge(protect(
            Router::new().route("/metrics", get(metrics_endpoint)),
            Access::Metrics,
        ))
        .merge(protect(
            Router::new().route("/v1/models", get(models)),
            Access::Models,
        ))
        .merge(protect(
            Router::new().route("/v1/chat/completions", post(completions)),
            Access::Completion,
        ))
        .merge(protect(admin, Access::Admin))
        .merge(protect(dlp_proposals, Access::DlpProposer))
        .merge(protect(dlp_approvals, Access::DlpApprover))
        .with_state(state)
        .layer(CatchPanicLayer::new())
        .layer(TraceLayer::new_for_http())
        // Include authentication, waiting for a permit, and handling.
        .layer(
            ServiceBuilder::new()
                .layer(HandleErrorLayer::new(|error: axum::BoxError| async {
                    handle_layer_error(error)
                }))
                .layer(TimeoutLayer::new(request_timeout)),
        )
        .layer(axum::middleware::from_fn(judge_runtime::report))
}

/// Turns tower layer errors (per-request timeouts) into JSON responses.
fn handle_layer_error(error: axum::BoxError) -> (StatusCode, Json<Value>) {
    if error.is::<tower::timeout::error::Elapsed>() {
        auth::json_error("request timed out", StatusCode::REQUEST_TIMEOUT)
    } else {
        tracing::error!(error = %error, "request failed in middleware stack");
        auth::json_error("internal server error", StatusCode::INTERNAL_SERVER_ERROR)
    }
}

async fn live() -> Json<Value> {
    Json(json!({"status":"ok","service":"miser"}))
}

async fn ready(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({"status":"ready","routes":state.config.tiers.len()}))
}

async fn models(State(state): State<Arc<AppState>>) -> Json<Value> {
    let models = state
        .provider
        .list_models()
        .await
        .unwrap_or_else(|_| json!({"data":[]}));
    Json(models)
}

/// Serves all gateway metrics in the Prometheus text exposition format.
async fn metrics_endpoint(State(state): State<Arc<AppState>>) -> Response {
    match state.metrics.render() {
        Ok(body) => (
            [(
                axum::http::header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4"),
            )],
            body,
        )
            .into_response(),
        Err(error) => {
            tracing::error!(error = %error, "failed to encode metrics");
            (StatusCode::INTERNAL_SERVER_ERROR, "metrics encoding failed").into_response()
        }
    }
}

async fn completions(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<request_auth::CompletionIdentity>,
    Extension(limits): Extension<Arc<request_limits::RequestLimits>>,
    Extension(judge_status): Extension<Arc<judge_runtime::ResponseStatus>>,
    Json(mut request): Json<ChatCompletionRequest>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let started = Instant::now();
    let authenticated_key = Some(identity.key);
    let dlp_engine = identity.engine;
    let dlp_generation = identity.generation;
    if let Some(key) = &authenticated_key {
        if let Some(rpm) = key.rate_limit_rpm {
            if !state.quotas.check_rate_limit(&key.id, rpm) {
                return Err(auth::json_error(
                    "rate limit exceeded for this API key",
                    StatusCode::TOO_MANY_REQUESTS,
                ));
            }
        }
        if let Some(cap) = key.monthly_budget_usd {
            if !state.quotas.check_budget(&key.id, cap) {
                return Err(auth::json_error(
                    "monthly budget exhausted for this API key",
                    StatusCode::PAYMENT_REQUIRED,
                ));
            }
        }
    }
    let budgeted = authenticated_key
        .as_ref()
        .is_some_and(|key| key.monthly_budget_usd.is_some());
    let choices = request_controls::constrain(
        &mut request,
        &state.config.provider.allowed_client_extensions,
        budgeted,
    )
    .map_err(|message| auth::json_error(message, StatusCode::BAD_REQUEST))?;
    let request_id = Uuid::new_v4().to_string();
    // Capture the client's requested model before routing overwrites
    // request.model; the usage ledger records both.
    let requested_model = request.model.clone();
    let stream_requested = request.stream.unwrap_or(false);
    let stream_slot = if stream_requested {
        Some(
            limits
                .try_stream(&authenticated_key.as_ref().expect("completion identity").id)
                .ok_or_else(|| {
                    auth::json_error(
                        "concurrent stream limit reached for this API key",
                        StatusCode::TOO_MANY_REQUESTS,
                    )
                })?,
        )
    } else {
        None
    };
    let dlp_enabled = dlp_engine.is_enabled();
    let dlp_policy = resolve_dlp_policy(&dlp_engine, authenticated_key.as_ref());
    let destination = dlp_engine.provider_destination();
    let restore_config = dlp_engine.restore_config(&dlp_policy);
    if restore_config.is_some() && stream_requested {
        return Err(auth::json_error(
            "DLP restoration requires a non-streaming request",
            StatusCode::BAD_REQUEST,
        ));
    }
    let trusted_restore = restore_config.is_some_and(|restore| {
        authenticated_key
            .as_ref()
            .is_some_and(|key| restore.trusted_key_ids.contains(&key.id))
    });
    let vault_deadline = restore_config
        .filter(|_| trusted_restore)
        .map(|restore| tokio::time::Instant::now() + Duration::from_millis(restore.ttl_ms));
    let mut vault = restore_config
        .cloned()
        .map(miser_dlp::vault::RequestVault::new);
    let cache_enabled = state.config.cache.enabled && vault.is_none();
    let cache_scope = dlp_enabled.then_some((dlp_policy.as_str(), dlp_generation));
    let dlp_key_id = authenticated_key.as_ref().map(|key| key.id.clone());
    let mut dlp_verdict = DlpVerdict::Clean;
    let input_dlp_ctx = DlpEventContext::input(&request_id, &dlp_policy, dlp_key_id.as_deref());
    let input_scan = if dlp_enabled
        && (vault.is_some()
            || dlp_engine.has_rules_for(&dlp_policy, DlpDirection::Input, destination))
    {
        let mut value = serde_json::to_value(&request).map_err(internal)?;
        let overflow = dlp_engine
            .queues_large_input(&dlp_policy, destination, &mut value)
            .map_err(dlp_error_response)?;
        let required = vault.is_some() || dlp_engine.enforces_input_for(&dlp_policy, destination);
        if overflow && !required {
            // Attachment inspection has its own budgets; only the text scan
            // is deferred. Do not retain a second JSON copy for PDF work.
            match state
                .inspect_input_pdfs(&dlp_engine, destination, &input_dlp_ctx, &value)
                .await
            {
                Ok(verdict) => dlp_verdict = dlp_verdict.merge(verdict),
                Err(blocked) => return Ok(blocked.into_response()),
            }
            dlp_verdict = dlp_verdict.merge(dlp_cpu::defer_input(
                &state,
                &dlp_engine,
                input_dlp_ctx.clone(),
                value,
            ));
            None
        } else {
            let ticket = overflow
                .then(|| state.dlp_cpu.admit_overflow())
                .transpose()
                .map_err(dlp_error_response)?;
            match before_vault_expiry(
                vault_deadline,
                dlp_cpu::inspect_request(
                    &state,
                    &dlp_engine,
                    &dlp_policy,
                    dlp_cpu::InputScan {
                        destination,
                        body: value,
                        vault: vault.take(),
                        trusted: trusted_restore,
                    },
                    ticket,
                ),
            )
            .await?
            {
                Ok(scan) => Some(scan),
                Err(DlpError::ScanUnavailable) if !required => None,
                Err(error) => return Err(dlp_error_response(error)),
            }
        }
    } else {
        None
    };
    if let Some(dlp_cpu::InspectedRequest {
        body: value,
        vault: inspected_vault,
        outcome,
    }) = input_scan
    {
        vault = inspected_vault;
        dlp_verdict = dlp_verdict.merge(DlpVerdict::from_outcome(&outcome));
        record_dlp_outcome_metrics(&state, &dlp_policy, "input", &outcome);
        state.dlp.emit_findings(
            &input_dlp_ctx,
            &outcome,
            dlp_verdict.as_str(),
            dlp_engine.policy_mode(&dlp_policy),
        );
        if outcome.is_blocked() {
            tracing::warn!(
                request_id = %request_id,
                policy = %dlp_policy,
                findings = outcome.findings.len(),
                "DLP blocked request before upstream"
            );
            return Ok(dlp_blocked_response());
        }
        if !outcome.is_clean() {
            tracing::warn!(
                request_id = %request_id,
                policy = %dlp_policy,
                findings = outcome.findings.len(),
                action = dlp_verdict.as_str(),
                "DLP findings on request"
            );
        }
        match before_vault_expiry(
            vault_deadline,
            state.inspect_input_pdfs(&dlp_engine, destination, &input_dlp_ctx, &value),
        )
        .await?
        {
            Ok(verdict) => dlp_verdict = dlp_verdict.merge(verdict),
            Err(blocked) => return Ok(blocked.into_response()),
        }
        if outcome.changed {
            request = serde_json::from_value(value).map_err(internal)?;
        }
    }
    let session_key = state
        .config
        .session
        .enabled
        .then(|| {
            let tenant = authenticated_key
                .as_ref()
                .map_or("-", |key| key.id.as_str());
            session::session_key(&request, tenant)
        })
        .flatten();
    let session_floor = session_key.as_ref().and_then(|key| state.session.get(key));
    let mut body = serde_json::to_value(&request).map_err(internal)?;
    let cache_key = cache_enabled.then(|| cache::scoped_request_hash(&body, cache_scope));
    if let Some((cached_body, cached_status, cached_headers, cached_tier, cached_model)) =
        cache_key.and_then(|key| state.cache.get(key))
    {
        // A hit short-circuits classification, so the per-key tier allowlist
        // has to be applied here or not at all. Previously this gate lived
        // only after classification, so a warm entry was served to a key that
        // is not allowed to see the tier that produced it -- including an
        // entry another tenant created. A disallowed tier is treated as a
        // miss rather than a 403: the request still gets classified and routed
        // normally below, where an allowed tier can serve it.
        if cached_tier_permitted(authenticated_key.as_ref(), &cached_tier, session_floor) {
            state.metrics.cache_hits_total.inc();
            let cache_ctx = DlpEventContext::output(
                &request_id,
                &dlp_policy,
                dlp_key_id.as_deref(),
                Some(&cached_model),
                Some(&cached_tier),
            );
            let cache_scan = scan_response_payload(
                &state,
                &dlp_engine,
                DlpDestination::Cache,
                &cached_body,
                &mut dlp_verdict,
                &cache_ctx,
            )
            .await?;
            if cache_scan.blocked {
                return Ok(dlp_blocked_output_response());
            }
            let cached_body = cache_scan.payload;
            record_usage(
                &state,
                authenticated_key.as_ref(),
                &cached_model,
                &requested_model,
                &cached_tier,
                accounting::Usage::default(),
                started.elapsed(),
                true,
                cached_status.as_u16(),
                &request_id,
            );
            let mut response = Response::builder().status(cached_status);
            for (name, value) in &cached_headers {
                response = response.header(name, value);
            }
            if dlp_enabled {
                response = response.header("x-miser-dlp", dlp_verdict.as_str());
            }
            return response
                .header(
                    "x-miser-request-id",
                    HeaderValue::from_str(&request_id).unwrap(),
                )
                .header("x-miser-cache", HeaderValue::from_static("hit-exact"))
                .body(axum::body::Body::from(cached_body))
                .map_err(internal);
        }
        tracing::debug!(
            key_id = authenticated_key.as_ref().map(|k| k.id.as_str()).unwrap_or("-"),
            tier = %cached_tier,
            "exact cache entry skipped: tier not permitted for this API key"
        );
    }
    // Only the final user text may vary. System messages, prior turns,
    // generation options, and the tenant and DLP scope must match exactly.
    let semantic_request = (cache_enabled
        && state.config.cache.semantic_enabled
        && choices == 1
        && request.response_format.is_none()
        && request.tools.as_ref().is_none_or(Vec::is_empty)
        && request.tool_choice.is_none()
        && !miser_policy::has_tool_history(&request)
        && !stream_requested)
        .then(|| semantic_cache::semantic_request(&body))
        .flatten()
        .map(|(prompt, context)| {
            let scope = semantic_tenant(authenticated_key.as_ref(), cache_scope);
            let partition = format!("{}:{scope}{context}", scope.len());
            let embedding = semantic_cache::embed_prompt(prompt);
            (prompt, partition, embedding)
        });
    let mut judge = judge_runtime::RequestJudge::new(
        &state,
        authenticated_key.as_ref().expect("completion identity"),
        &requested_model,
        &request_id,
        &judge_status,
    );
    if let Some((prompt, partition, embedding)) = &semantic_request {
        if let Some(hit) = state
            .semantic_cache
            .lookup(embedding, partition)
            .filter(|hit| {
                cached_tier_permitted(authenticated_key.as_ref(), &hit.tier, session_floor)
            })
        {
            let validated =
                if destination == DlpDestination::External && state.quality_judge.is_some() {
                    judge
                        .evaluate("equivalence", |judge| {
                            judge.equivalence_query(prompt, &hit.prompt_text)
                        })
                        .await
                        == Some(true)
                } else {
                    hit.similarity >= state.config.cache.similarity_threshold
                        && prompt
                            .split_whitespace()
                            .eq(hit.prompt_text.split_whitespace())
                };
            if validated {
                state.metrics.semantic_hits_total.inc();
                let semantic_ctx = DlpEventContext::output(
                    &request_id,
                    &dlp_policy,
                    dlp_key_id.as_deref(),
                    Some(&hit.model),
                    Some(&hit.tier),
                );
                let semantic_scan = scan_response_payload(
                    &state,
                    &dlp_engine,
                    DlpDestination::Cache,
                    &hit.body,
                    &mut dlp_verdict,
                    &semantic_ctx,
                )
                .await?;
                if semantic_scan.blocked {
                    return Ok(dlp_blocked_output_response());
                }
                let hit_body = semantic_scan.payload;
                record_usage(
                    &state,
                    authenticated_key.as_ref(),
                    &hit.model,
                    &requested_model,
                    &hit.tier,
                    accounting::Usage::default(),
                    started.elapsed(),
                    true,
                    hit.status.as_u16(),
                    &request_id,
                );
                let mut response = Response::builder().status(hit.status);
                for (name, value) in &hit.headers {
                    response = response.header(name, value);
                }
                if dlp_enabled {
                    response = response.header("x-miser-dlp", dlp_verdict.as_str());
                }
                return response
                    .header(
                        "x-miser-request-id",
                        HeaderValue::from_str(&request_id).unwrap(),
                    )
                    .header("x-miser-cache", HeaderValue::from_static("hit-semantic"))
                    .header(
                        "x-miser-semantic-similarity",
                        HeaderValue::from_str(&format!("{:.3}", hit.similarity)).unwrap(),
                    )
                    .body(axum::body::Body::from(hit_body))
                    .map_err(internal);
            }
        }
    }
    let semantic_store = semantic_request
        .map(|(prompt, partition, embedding)| (prompt.to_owned(), partition, embedding));
    state.metrics.cache_misses_total.inc();
    // The provider can be explicitly internal; a classifier with a network
    // stage is not. Inspect its own outbound copy before any remote scoring.
    let classifier_config = &state.config.classifier;
    let classifier_copy = if destination == DlpDestination::Internal
        && (classifier_config.mode != miser_types::ClassifierMode::Heuristic
            || classifier_config.cascade.enabled)
        && dlp_engine.has_rules_for(&dlp_policy, DlpDirection::Input, DlpDestination::External)
    {
        let value = serde_json::to_value(&request).map_err(internal)?;
        let scanned = match before_vault_expiry(
            vault_deadline,
            dlp_cpu::inspect_request(
                &state,
                &dlp_engine,
                &dlp_policy,
                dlp_cpu::InputScan {
                    destination: DlpDestination::External,
                    body: value,
                    vault: None,
                    trusted: false,
                },
                None,
            ),
        )
        .await?
        {
            Ok(scan) => Some(scan),
            Err(DlpError::ScanUnavailable)
                if !dlp_engine.enforces_input_for(&dlp_policy, DlpDestination::External) =>
            {
                None
            }
            Err(error) => return Err(dlp_error_response(error)),
        };
        if let Some(dlp_cpu::InspectedRequest {
            body: value,
            outcome,
            ..
        }) = scanned
        {
            let verdict = DlpVerdict::from_outcome(&outcome);
            record_dlp_outcome_metrics(&state, &dlp_policy, "input", &outcome);
            state.dlp.emit_findings(
                &input_dlp_ctx,
                &outcome,
                verdict.as_str(),
                dlp_engine.policy_mode(&dlp_policy),
            );
            if outcome.is_blocked() {
                return Ok(dlp_blocked_response());
            }
            dlp_verdict = dlp_verdict.merge(verdict);
            outcome
                .changed
                .then(|| serde_json::from_value(value).map_err(internal))
                .transpose()?
        } else {
            None
        }
    } else {
        None
    };
    let mut classification = before_vault_expiry(
        vault_deadline,
        state
            .classifier
            .classify_metered(classifier_copy.as_ref().unwrap_or(&request), &mut judge),
    )
    .await?
    .map_err(|error| match error {
        miser_classifier::ClassifierError::SecurityRefused { .. } => auth::json_error(
            "request declined by classifier policy",
            StatusCode::FORBIDDEN,
        ),
        error => internal(error),
    })?;
    let classified_tier = classification.tier;
    if let Some(session_tier) = session_floor {
        if session_tier > classification.tier {
            classification.tier = session_tier;
            classification.reasons.push("session-continuity".into());
        }
    }
    let mut route = state
        .policy
        .select(&request, &classification)
        .map_err(internal)?;
    let decision = state.policy.tier_decision(&request, &classification);
    let effective_tier = decision.tier;
    let tier_floor = decision
        .floor
        .or_else(|| (classification.tier > classified_tier).then_some("session_continuity"));
    // Catalog routing: swap the tier route's model for the tier's pinned
    // (or failover-promoted) model. Params (max_tokens, temperature) stay
    // from the config route; only the model id is catalog-driven.
    if state.catalog.enabled() {
        if let Some(model) = state.catalog.active_model(effective_tier) {
            route.model = model;
        }
    }
    state
        .metrics
        .tier_requests_total
        .with_label_values(&[&format_tier(effective_tier)])
        .inc();
    if effective_tier > classification.tier {
        // A pre-flight floor, not a quality decision. This must not touch
        // `quality_escalations_total`: agentic traffic floors to Hard by
        // construction, so folding these in made that counter report the
        // judge as active on requests it never graded, and double-counted
        // the ones that genuinely were escalated.
        state.metrics.tier_floors_total.inc();
    }
    // Per-key tier gating: an empty allowlist means all tiers are allowed.
    if let Some(key) = &authenticated_key {
        let tier_name = format_tier(effective_tier);
        if !tier_permitted(Some(key), &tier_name) {
            return Err(auth::json_error(
                format!("tier '{tier_name}' is not allowed for this API key").as_str(),
                StatusCode::FORBIDDEN,
            ));
        }
    }
    if let Some(key) = session_key {
        state.session.update(&key, effective_tier);
    }
    let estimate = accounting::Estimate::for_model(
        &state.config,
        &route.model,
        apply_route(&mut body, &request, &route, choices, budgeted),
    );
    let key = authenticated_key.as_ref();
    let (upstream, reservation) = before_vault_expiry(
        vault_deadline,
        state.forward_completion(body, effective_tier, &route.model, key, estimate),
    )
    .await??;
    let wire_limit = dlp_engine.max_scan_bytes().saturating_mul(8).max(64 * 1024);
    let buffer_limit = (vault.is_some()
        || dlp_engine.has_primary_output_for(&dlp_policy, destination))
    .then_some(wire_limit);
    let selected_route = route.clone();
    if !stream_requested && upstream.status().is_success() {
        let mut settled_status = upstream.status();
        let mut settled_headers = safe_response_headers(upstream.headers());
        let payload = before_vault_expiry(
            vault_deadline,
            state.read_completion(upstream, effective_tier, &route.model, buffer_limit),
        )
        .await??;
        let mut settled_usage = estimate.read_json(&payload);
        state.settle_budget(key, reservation, settled_usage.cost_usd);
        let initial_tier = format_tier(effective_tier);
        let mut output_dlp_ctx = DlpEventContext::output(
            &request_id,
            &dlp_policy,
            dlp_key_id.as_deref(),
            Some(&selected_route.model),
            Some(&initial_tier),
        );
        let input_dlp_verdict = dlp_verdict;
        let first_scan = before_vault_expiry(
            vault_deadline,
            scan_response_payload(
                &state,
                &dlp_engine,
                destination,
                &payload,
                &mut dlp_verdict,
                &output_dlp_ctx,
            ),
        )
        .await??;
        if first_scan.blocked {
            record_usage(
                &state,
                authenticated_key.as_ref(),
                &selected_route.model,
                &requested_model,
                &format_tier(effective_tier),
                settled_usage,
                started.elapsed(),
                false,
                settled_status.as_u16(),
                &request_id,
            );
            tracing::warn!(
                request_id = %request_id,
                policy = %dlp_policy,
                "DLP blocked model output"
            );
            return Ok(dlp_blocked_output_response());
        }
        let mut payload = first_scan.payload;
        let mut selected_route = selected_route;
        let mut effective_tier = effective_tier;
        let mut escalated = false;
        if state.config.quality.enabled && vault.is_none() && choices == 1 {
            // Internal completion text must not be forwarded to a remote judge.
            let allow_remote_judge = destination == DlpDestination::External;
            let check = state
                .score_completion(
                    &request,
                    &classification,
                    &payload,
                    allow_remote_judge,
                    &mut judge,
                )
                .await;
            if !check.passed && state.config.quality.escalate_on_failure {
                if let Some(escalated_tier) = state.policy.escalated_tier(&request, &classification)
                {
                    if tier_permitted(key, &format_tier(escalated_tier)) {
                        let next_route = state
                            .policy
                            .next(&request, &classification)
                            .ok()
                            .flatten()
                            .and_then(|mut next| {
                                if state.catalog.enabled() {
                                    if let Some(model) = state.catalog.active_model(escalated_tier)
                                    {
                                        next.model = model;
                                    }
                                }
                                (next.model != selected_route.model).then_some(next)
                            });
                        if let Some(next_route) = next_route {
                            let model = &next_route.model;
                            let mut body = serde_json::to_value(&request).map_err(internal)?;
                            let estimate = accounting::Estimate::for_model(
                                &state.config,
                                model,
                                apply_route(&mut body, &request, &next_route, choices, budgeted),
                            );
                            if let Ok((retry, reservation)) = state
                                .forward_completion(body, escalated_tier, model, key, estimate)
                                .await
                            {
                                let status = retry.status();
                                let headers = safe_response_headers(retry.headers());
                                if status.is_success() {
                                    if let Ok(retried) = state
                                        .read_completion(retry, escalated_tier, model, buffer_limit)
                                        .await
                                    {
                                        let usage = estimate.read_json(&retried);
                                        state.settle_budget(key, reservation, usage.cost_usd);
                                        settled_usage.add(usage);
                                        output_dlp_ctx.model = Some(model.clone());
                                        output_dlp_ctx.tier = Some(format_tier(escalated_tier));
                                        let mut retry_verdict = input_dlp_verdict;
                                        // An unservable retry does not invalidate the
                                        // already inspected first response.
                                        if let Ok(scan) = scan_response_payload(
                                            &state,
                                            &dlp_engine,
                                            destination,
                                            &retried,
                                            &mut retry_verdict,
                                            &output_dlp_ctx,
                                        )
                                        .await
                                        {
                                            if !scan.blocked
                                                && state
                                                    .score_completion(
                                                        &request,
                                                        &classification,
                                                        &scan.payload,
                                                        allow_remote_judge,
                                                        &mut judge,
                                                    )
                                                    .await
                                                    .score
                                                    >= check.score
                                            {
                                                payload = scan.payload;
                                                dlp_verdict = retry_verdict;
                                                settled_status = status;
                                                settled_headers = headers;
                                                selected_route = next_route;
                                                effective_tier = escalated_tier;
                                                escalated = true;
                                                state.metrics.quality_escalations_total.inc();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if escalated {
                // The escalated response carries the usage, so the
                // deterministic/empty markers from the first attempt must
                // not leak into the returned headers below.
                tracing::debug!(
                    request_id = %request_id,
                    tier = %format_tier(effective_tier),
                    score = %check.score,
                    "quality gate escalated response"
                );
            }
        }
        // Real usage from every upstream call this request made, attributed
        // to the key. `settled_usage` already sums a quality-gate escalation's
        // discarded attempt, so re-parsing the final payload here would drop
        // it and under-report the client's actual spend.
        record_usage(
            &state,
            authenticated_key.as_ref(),
            &selected_route.model,
            &requested_model,
            &format_tier(effective_tier),
            settled_usage,
            started.elapsed(),
            false,
            settled_status.as_u16(),
            &request_id,
        );
        // The tier recorded here is the one that actually produced this
        // response, i.e. the escalated tier if the quality gate fired, so a
        // later hit is gated against the tier it is really being credited to.
        let served_tier = format_tier(effective_tier);
        let cache_payload = if cache_key.is_some() || semantic_store.is_some() {
            cacheable_dlp_payload(&state, &dlp_engine, &dlp_policy, destination, &payload).await
        } else {
            None
        };
        if let (Some(cache_key), Some(cached)) = (cache_key, cache_payload.as_ref()) {
            state.cache.store(
                cache_key,
                cached.clone(),
                settled_status,
                settled_headers.clone(),
                served_tier.clone(),
                selected_route.model.clone(),
            );
        }
        // Semantic cache gets the final (quality-gated, possibly escalated)
        // response so near-duplicate requests reuse the best answer.
        //
        // Skipped when this response contains `tool_calls`. The lookup guard
        // already refuses to serve tool-bearing *requests*, but the mirror of
        // that mattered too: a tool-calling body stored here can be replayed to
        // a plain, tool-free turn, and the client would act on a `tool_calls`
        // entry for tools it never declared. A response that cannot be served
        // to anything is not worth caching.
        if let (Some((prompt_text, tenant, embedding)), Some(cached)) =
            (semantic_store, cache_payload)
        {
            let cacheable = serde_json::from_slice::<Value>(&cached)
                .ok()
                .is_some_and(|body| {
                    body["choices"].as_array().is_some_and(|choices| {
                        !choices.is_empty()
                            && choices.iter().all(|choice| {
                                let message = &choice["message"];
                                message.get("function_call").is_none_or(Value::is_null)
                                    && message["tool_calls"].as_array().is_none_or(Vec::is_empty)
                            })
                    })
                });
            if cacheable {
                state.semantic_cache.store(
                    embedding,
                    semantic_cache::StoredResponse {
                        prompt_text,
                        body: cached,
                        status: settled_status,
                        headers: settled_headers.clone(),
                        tier: served_tier,
                        model: selected_route.model.clone(),
                        tenant,
                    },
                );
            }
        }
        if let Some(mut vault) = vault {
            let mut value: Value = serde_json::from_slice(&payload)
                .map_err(|_| dlp_error_response(DlpError::RestoreFailed))?;
            vault
                .restore_response(&mut value, trusted_restore)
                .map_err(dlp_error_response)?;
            // Always serialize the parsed object: discarded duplicate keys in
            // provider bytes must not be replayed. This payload is never cached.
            payload = bytes::Bytes::from(serde_json::to_vec(&value).map_err(internal)?);
        }
        let mut response = Response::builder().status(settled_status);
        for (name, value) in &settled_headers {
            response = response.header(name, value);
        }
        if dlp_enabled {
            response = response.header("x-miser-dlp", dlp_verdict.as_str());
        }
        return classification_headers(response, &classification, classified_tier, tier_floor)
            .header(
                "x-miser-request-id",
                HeaderValue::from_str(&request_id).unwrap(),
            )
            .header("x-miser-cache", HeaderValue::from_static("miss"))
            .header(
                "x-miser-escalated",
                HeaderValue::from_static(if escalated { "true" } else { "false" }),
            )
            .header(
                "x-miser-tier",
                HeaderValue::from_str(&format_tier(effective_tier)).unwrap(),
            )
            .header(
                "x-miser-model",
                HeaderValue::from_str(&selected_route.model).unwrap(),
            )
            .body(axum::body::Body::from(payload))
            .map_err(internal);
    }
    // Streaming owns the key and attribution; no more judge calls run here.
    drop(judge);
    let status = upstream.status();
    let safe_headers = safe_response_headers(upstream.headers());
    let content_type = safe_headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bounded = if stream_requested
        && status.is_success()
        && miser_dlp::stream::is_sse_content_type(&content_type)
    {
        miser_dlp::stream::BoundedSse::new(
            Arc::clone(&dlp_engine),
            &dlp_policy,
            destination,
            wire_limit,
        )
    } else {
        None
    };
    // Blocking or otherwise unbounded output policies keep the pre-header
    // verdict guarantee. Only a proven bounded scan can release earlier.
    if stream_requested && status.is_success() && buffer_limit.is_some() && bounded.is_none() {
        let payload = state
            .read_completion(upstream, effective_tier, &route.model, buffer_limit)
            .await?;
        let usage = estimate.read_response(&content_type, &payload);
        state.settle_budget(key, reservation, usage.cost_usd);
        let tier_name = format_tier(effective_tier);
        record_usage(
            &state,
            authenticated_key.as_ref(),
            &route.model,
            &requested_model,
            &tier_name,
            usage,
            started.elapsed(),
            false,
            status.as_u16(),
            &request_id,
        );
        let output_ctx = DlpEventContext::output(
            &request_id,
            &dlp_policy,
            dlp_key_id.as_deref(),
            Some(&route.model),
            Some(&tier_name),
        );
        let job = dlp_cpu::WireScan {
            engine: Arc::clone(&dlp_engine),
            policy: dlp_policy.clone(),
            destination,
            content_type: content_type.clone(),
            body: payload.clone(),
        };
        let state_for_scan = Arc::clone(&state);
        let scanned = state
            .dlp_cpu
            .run(move || job.scan(&state_for_scan, dlp_cpu::WireNlp::Auto))
            .await;
        let (body, outcome, blocked) = match scanned {
            Ok(scan) => (bytes::Bytes::from(scan.body), scan.outcome, scan.blocked),
            Err(DlpError::ScanUnavailable)
                if !dlp_engine.enforces_output_for(&dlp_policy, destination) =>
            {
                (payload, Outcome::default(), false)
            }
            Err(error) => return Err(dlp_error_response(error)),
        };
        let output_verdict = DlpVerdict::from_outcome(&outcome);
        dlp_verdict = dlp_verdict.merge(output_verdict);
        record_dlp_outcome_metrics(&state, &dlp_policy, "output", &outcome);
        state.dlp.emit_findings(
            &output_ctx,
            &outcome,
            output_verdict.as_str(),
            dlp_engine.policy_mode(&dlp_policy),
        );
        if !outcome.is_clean() {
            tracing::warn!(
                request_id = %request_id,
                policy = %dlp_policy,
                findings = outcome.findings.len(),
                action = dlp_verdict.as_str(),
                "DLP findings on streamed response"
            );
        }
        if blocked {
            tracing::warn!(
                request_id = %request_id,
                policy = %dlp_policy,
                "DLP blocked streamed model output"
            );
            return Ok(dlp_blocked_output_response());
        }
        let mut response = Response::builder().status(status);
        for (name, value) in &safe_headers {
            response = response.header(name, value);
        }
        response = response
            .header(
                "x-miser-request-id",
                HeaderValue::from_str(&request_id).unwrap(),
            )
            .header("x-miser-cache", HeaderValue::from_static("miss"))
            .header("x-miser-tier", HeaderValue::from_str(&tier_name).unwrap())
            .header(
                "x-miser-model",
                HeaderValue::from_str(&route.model).unwrap(),
            );
        response = classification_headers(response, &classification, classified_tier, tier_floor);
        if dlp_enabled {
            response = response.header("x-miser-dlp", dlp_verdict.as_str());
        }
        return response
            .body(axum::body::Body::from(body))
            .map_err(internal);
    }
    let streamed_dlp = bounded.is_some();
    let body = if status.is_success() {
        let shadow_only = stream_requested
            && !streamed_dlp
            && dlp_engine.has_output_rules_for(&dlp_policy, destination);
        let scan_context = (streamed_dlp || shadow_only).then(|| {
            DlpEventContext::output(
                &request_id,
                &dlp_policy,
                dlp_key_id.as_deref(),
                Some(&selected_route.model),
                Some(&format_tier(effective_tier)),
            )
        });
        let observer = shadow_only.then(|| {
            (
                Arc::clone(&dlp_engine),
                scan_context.clone().expect("shadow context"),
            )
        });
        let bounded_audit = if streamed_dlp {
            scan_context.map(|ctx| (Arc::clone(&state), ctx))
        } else {
            None
        };
        let mode = dlp_engine.policy_mode(&dlp_policy);
        let metering_limit = if shadow_only {
            wire_limit.min(state.config.max_buffered_response_bytes)
        } else {
            USAGE_TAIL_BYTES
        };
        let state = Arc::clone(&state);
        let model = selected_route.model.clone();
        let request_id = request_id.clone();
        let finalizer = move |body: &[u8], end: StreamEnd, truncated: bool| {
            let _stream_slot = stream_slot;
            if matches!(end, StreamEnd::Complete) && !truncated {
                if let Some((engine, ctx)) = observer {
                    let observe = move |state: &AppState, ctx: &DlpEventContext, scan: Result<miser_dlp::stream::StreamScan, DlpError>| {
                        if let Ok(scan) = scan {
                            record_dlp_outcome_metrics(state, &ctx.policy, ctx.phase, &scan.outcome);
                            state.dlp.emit_findings(ctx, &scan.outcome, DlpVerdict::from_outcome(&scan.outcome).as_str(), mode);
                        }
                    };
                    if let Ok(cpu_slot) = state.dlp_cpu.reserve() {
                        let wants_nlp =
                            engine.nlp_plan(&ctx.policy, DlpDirection::Output, destination)
                                != NlpPlan::Disabled;
                        let nlp = if wants_nlp {
                            match state
                                .dlp_nlp
                                .as_ref()
                                .and_then(|nlp| nlp.try_reserve().ok())
                            {
                                Some(slot) => dlp_cpu::WireNlp::Reserved(slot),
                                None => {
                                    state.record_nlp_batch("output", "unavailable");
                                    dlp_cpu::WireNlp::Skip
                                }
                            }
                        } else {
                            dlp_cpu::WireNlp::Skip
                        };
                        // Charge both slots before copying the retained body.
                        let job = dlp_cpu::WireScan {
                            engine,
                            policy: ctx.policy.clone(),
                            destination,
                            content_type: content_type.clone(),
                            body: bytes::Bytes::copy_from_slice(body),
                        };
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            let worker_state = Arc::clone(&state);
                            let result = state
                                .dlp_cpu
                                .run_reserved(cpu_slot, move || job.scan(&worker_state, nlp))
                                .await;
                            observe(&state, &ctx, result);
                        });
                    }
                }
            }
            match end {
                StreamEnd::Complete => {
                    state.report_upstream_outcome(effective_tier, &model, Some(status))
                }
                StreamEnd::UpstreamError => {
                    state.metrics.upstream_errors_total.inc();
                    state.report_upstream_outcome(effective_tier, &model, None);
                }
                StreamEnd::ClientDropped => {}
            }
            let usage = estimate.read_response(&content_type, body);
            state.settle_budget(authenticated_key.as_ref(), reservation, usage.cost_usd);
            record_usage(
                &state,
                authenticated_key.as_ref(),
                &model,
                &requested_model,
                &format_tier(effective_tier),
                usage,
                started.elapsed(),
                false,
                status.as_u16(),
                &request_id,
            );
        };
        let metered = MeteredStream::new(upstream.bytes_stream(), metering_limit, finalizer);
        if let Some(scanner) = bounded {
            let (audit_state, ctx) = bounded_audit.expect("bounded scan context");
            let scan_pool = audit_state.dlp_cpu.clone();
            axum::body::Body::from_stream(bounded_output_stream(
                metered,
                scanner,
                scan_pool,
                move |outcome| {
                    record_dlp_outcome_metrics(&audit_state, &ctx.policy, ctx.phase, &outcome);
                    audit_state.dlp.emit_findings(
                        &ctx,
                        &outcome,
                        DlpVerdict::from_outcome(&outcome).as_str(),
                        mode,
                    );
                },
            ))
        } else {
            axum::body::Body::from_stream(metered)
        }
    } else {
        // HTTP rejections do not spend generation tokens.
        record_usage(
            &state,
            key,
            &selected_route.model,
            &requested_model,
            &format_tier(effective_tier),
            accounting::Usage::default(),
            started.elapsed(),
            false,
            status.as_u16(),
            &request_id,
        );
        if vault.is_some() {
            return Ok((
                status,
                Json(json!({"error":{"message":"upstream rejected the request"}})),
            )
                .into_response());
        }
        axum::body::Body::from(
            read_response_bytes(upstream, state.config.max_buffered_response_bytes)
                .await
                .map_err(upstream_read_error)?,
        )
    };
    let mut response = Response::builder().status(status);
    if status.is_success() {
        response = response.extension(request_limits::Streaming);
    }
    for (name, value) in &safe_headers {
        response = response.header(name, value);
    }
    response = response
        .header(
            "x-miser-request-id",
            HeaderValue::from_str(&request_id).unwrap(),
        )
        .header("x-miser-cache", HeaderValue::from_static("miss"))
        .header(
            "x-miser-tier",
            HeaderValue::from_str(&format_tier(effective_tier)).unwrap(),
        )
        .header(
            "x-miser-model",
            HeaderValue::from_str(&selected_route.model).unwrap(),
        );
    response = classification_headers(response, &classification, classified_tier, tier_floor);
    if streamed_dlp {
        response = response.header("x-miser-dlp", "pending");
    } else if dlp_enabled {
        response = response.header("x-miser-dlp", dlp_verdict.as_str());
    }
    response.body(body).map_err(internal)
}

fn upstream_read_error(error: ProviderError) -> (StatusCode, Json<Value>) {
    match error {
        ProviderError::ResponseTooLarge { .. } => (
            StatusCode::BAD_GATEWAY,
            Json(
                json!({"error":{"code":"upstream_response_too_large","message":"the upstream response exceeds the buffer limit"}}),
            ),
        ),
        other => internal(other),
    }
}

fn classification_headers(
    mut response: axum::http::response::Builder,
    classification: &miser_types::ClassificationResult,
    classified_tier: ComplexityTier,
    tier_floor: Option<&'static str>,
) -> axum::http::response::Builder {
    response = response
        .header("x-miser-classifier", classification.classifier.as_str())
        .header("x-miser-confidence", classification.confidence.to_string())
        .header("x-miser-classified-tier", format_tier(classified_tier));
    // TaskType is a closed enum; only its wire names can be emitted.
    if let Some(task) = classification.task {
        let task = serde_json::to_string(&task).unwrap();
        response = response.header("x-miser-task", task.trim_matches('"'));
    }
    if let Some(effort @ ("low" | "medium" | "high")) = classification
        .extra
        .get("reasoning_effort")
        .and_then(Value::as_str)
    {
        response = response.header("x-miser-reasoning-effort", effort);
    }
    if let Some(floor) = tier_floor {
        response = response.header("x-miser-tier-floor", floor);
    }
    response
}

/// The cache partition a semantic entry belongs to.
///
/// An API key's id, so a hit can only ever be served back to the tenant that
/// produced it. Open-access mode (no admin key and an empty key store) has no
/// tenants to separate, and every caller is the same operator, so it shares one
/// partition rather than each getting a private one that could never hit.
fn semantic_tenant(key: Option<&auth::ApiKey>, scope: Option<(&str, u64)>) -> String {
    let tenant = key.map_or(OPEN_ACCESS_TENANT, |key| key.id.as_str());
    match scope {
        Some((policy, generation)) => format!("{generation}:{tenant}:{policy}"),
        None => tenant.to_owned(),
    }
}

/// Partition used when the gateway is in open-access setup mode.
const OPEN_ACCESS_TENANT: &str = "open-access";

fn format_tier(tier: ComplexityTier) -> String {
    serde_json::to_string(&tier)
        .unwrap()
        .trim_matches('"')
        .to_owned()
}

/// Whether `key` is allowed to be served by `tier`.
///
/// An absent key, or a key with an empty allowlist, permits every tier. Lives
/// here rather than inline at each call site because it now guards three paths
/// -- the two cache short-circuits and the post-classification gate -- and a
/// per-key allowlist that is enforced on one of them and skipped on the others
/// is an authorization hole, not a style question.
fn tier_permitted(key: Option<&auth::ApiKey>, tier: &str) -> bool {
    match key {
        None => true,
        Some(key) if key.allowed_tiers.is_empty() => true,
        Some(key) => key
            .allowed_tiers
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(tier)),
    }
}

fn cached_tier_permitted(
    key: Option<&auth::ApiKey>,
    tier: &str,
    floor: Option<ComplexityTier>,
) -> bool {
    tier_permitted(key, tier)
        && floor.is_none_or(|floor| {
            let deserializer =
                serde::de::value::StrDeserializer::<serde::de::value::Error>::new(tier);
            <ComplexityTier as serde::Deserialize>::deserialize(deserializer)
                .is_ok_and(|tier| tier >= floor)
        })
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Attribute one request's reconciled usage and cost to its key. The admin
/// key has a synthetic key id.
#[allow(clippy::too_many_arguments)]
fn record_usage(
    state: &AppState,
    key: Option<&auth::ApiKey>,
    model: &str,
    requested_model: &str,
    tier: &str,
    usage: accounting::Usage,
    latency: Duration,
    cached: bool,
    status: u16,
    request_id: &str,
) {
    let Some(key) = key else { return };
    state.usage.record(&usage::UsageRecord {
        ts: unix_now(),
        key_id: key.id.clone(),
        client: key.client.clone(),
        model: model.to_string(),
        requested_model: requested_model.to_string(),
        tier: tier.to_string(),
        prompt_tokens: usage.tokens.0,
        completion_tokens: usage.tokens.1,
        cost_usd: usage.cost_usd,
        latency_ms: latency.as_millis() as u64,
        cached,
        status,
        request_id: request_id.to_string(),
        judge_call: false,
    });
}

/// Apply the route and estimate input plus capped generation for the attempt.
fn apply_route(
    body: &mut Value,
    request: &ChatCompletionRequest,
    route: &miser_types::TierModelRouteConfig,
    choices: u64,
    budgeted: bool,
) -> (u64, u64) {
    body["model"] = Value::String(route.model.clone());
    let requested_limit = request.max_completion_tokens.or(request.max_tokens);
    let limit = match (requested_limit, route.max_tokens) {
        (Some(requested), Some(cap)) => requested.min(cap),
        (Some(limit), None) | (None, Some(limit)) => limit,
        (None, None) => 512,
    };
    if requested_limit != Some(limit) {
        let field = if request.max_completion_tokens.is_some() {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body[field] = json!(limit);
    }
    if request.stream == Some(true) {
        // Some OpenAI-compatible backends send usage only when requested.
        if let Some(options) = body
            .get_mut("stream_options")
            .and_then(Value::as_object_mut)
        {
            options.insert("include_usage".into(), Value::Bool(true));
        } else {
            body["stream_options"] = json!({"include_usage":true});
        }
    }
    if request.temperature.is_none() {
        if let Some(temperature) = route.temperature {
            body["temperature"] = json!(temperature);
        }
    }
    let prompt = if budgeted {
        request_controls::budget_prompt_tokens(body)
    } else {
        request_controls::prompt_tokens(body)
    };
    (prompt, u64::from(limit) * choices)
}

#[derive(Clone, Copy)]
struct BudgetReservation {
    window: u32,
    amount: f64,
}

/// Relays an upstream success and settles accounting exactly once, including
/// when the client drops the response before the provider reports usage.
struct MeteredStream<S> {
    inner: S,
    tail: Vec<u8>,
    limit: usize,
    truncated: bool,
    finalize: Option<StreamFinalizer>,
}

enum StreamEnd {
    Complete,
    UpstreamError,
    ClientDropped,
}

type StreamFinalizer = Box<dyn FnOnce(&[u8], StreamEnd, bool) + Send>;

/// Bytes of relayed body kept for usage extraction. An SSE frame carrying a
/// `usage` block is well under a kilobyte, so this is generous while staying
/// independent of generation length.
const USAGE_TAIL_BYTES: usize = 8 * 1024;

impl<S> MeteredStream<S> {
    fn new(
        inner: S,
        limit: usize,
        finalize: impl FnOnce(&[u8], StreamEnd, bool) + Send + 'static,
    ) -> Self {
        Self {
            inner,
            tail: Vec::new(),
            limit,
            truncated: false,
            finalize: Some(Box::new(finalize)),
        }
    }

    fn finish(&mut self, end: StreamEnd) {
        if let Some(finalize) = self.finalize.take() {
            finalize(&self.tail, end, self.truncated);
        }
    }
}

impl<S> Drop for MeteredStream<S> {
    fn drop(&mut self) {
        self.finish(StreamEnd::ClientDropped);
    }
}

impl<S> futures_util::Stream for MeteredStream<S>
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Unpin,
{
    type Item = Result<bytes::Bytes, reqwest::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        let polled = std::pin::Pin::new(&mut this.inner).poll_next(cx);
        match polled {
            std::task::Poll::Ready(Some(item)) => {
                match &item {
                    Ok(bytes) => {
                        let excess = (this.tail.len() + bytes.len()).saturating_sub(this.limit);
                        this.truncated |= excess != 0;
                        this.tail.drain(..excess.min(this.tail.len()));
                        let suffix = &bytes[bytes.len().saturating_sub(this.limit)..];
                        this.tail.extend_from_slice(suffix);
                    }
                    Err(_) => this.finish(StreamEnd::UpstreamError),
                }
                std::task::Poll::Ready(Some(item))
            }
            std::task::Poll::Ready(None) => {
                this.finish(StreamEnd::Complete);
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

fn bounded_output_stream(
    input: impl futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
    scanner: miser_dlp::stream::BoundedSse,
    pool: dlp_cpu::ScanPool,
    audit: impl FnOnce(Outcome) + Send + 'static,
) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> {
    use futures_util::StreamExt as _;
    futures_util::stream::unfold(
        Some((Box::pin(input), scanner, pool, audit)),
        |state| async move {
            let (mut input, mut scanner, pool, audit) = state?;
            loop {
                match input.next().await {
                    Some(Ok(chunk)) => match pool
                        .run(move || {
                            let body = scanner.push(&chunk)?;
                            Ok((scanner, body))
                        })
                        .await
                    {
                        Ok((next, body)) if body.is_empty() => {
                            scanner = next;
                        }
                        Ok((next, body)) => {
                            return Some((Ok(body), Some((input, next, pool, audit))));
                        }
                        Err(error) => return Some((Err(std::io::Error::other(error)), None)),
                    },
                    Some(Err(_)) => {
                        return Some((
                            Err(std::io::Error::other("upstream stream ended unexpectedly")),
                            None,
                        ));
                    }
                    None => match pool.run(move || scanner.finish()).await {
                        Ok(scan) => {
                            audit(scan.outcome);
                            return (!scan.body.is_empty()).then_some((Ok(scan.body), None));
                        }
                        Err(error) => return Some((Err(std::io::Error::other(error)), None)),
                    },
                }
            }
        },
    )
}

/// Parse a reporting window query value ("24h" | "7d" | "30d" | "all")
/// into a lower-bound unix timestamp; `None` means no lower bound.
///
/// Only an explicit `all` returns `None`. Anything unrecognised used to fall
/// into the same arm, so a typo like `window=90d` silently selected all retained
/// history. Unknown values fall back to the 30-day default and say so.
fn window_since(window: Option<&str>) -> Option<u64> {
    let now = unix_now();
    match window.unwrap_or("30d") {
        "24h" => Some(now.saturating_sub(24 * 3_600)),
        "7d" => Some(now.saturating_sub(7 * 86_400)),
        "30d" => Some(now.saturating_sub(30 * 86_400)),
        "all" => None,
        other => {
            tracing::warn!(
                window = other,
                "unrecognised usage window; falling back to 30d (`all` means no lower bound)"
            );
            Some(now.saturating_sub(30 * 86_400))
        }
    }
}
fn internal<E: std::fmt::Display>(error: E) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({"error":{"message":error.to_string()}})),
    )
}

fn dlp_change_error(error: DlpChangeError) -> (StatusCode, Json<Value>) {
    let (message, status) = match error {
        DlpChangeError::Invalid(message) => (message, StatusCode::BAD_REQUEST),
        DlpChangeError::KeyPolicyConflict(message) => (message, StatusCode::CONFLICT),
        DlpChangeError::ApprovalRequired => (
            "DLP change requires a proposal and separate approval".into(),
            StatusCode::CONFLICT,
        ),
        DlpChangeError::ApprovalDisabled | DlpChangeError::PendingNotFound => {
            ("DLP proposal not found".into(), StatusCode::NOT_FOUND)
        }
        DlpChangeError::Unauthorized => (
            "DLP role credential required".into(),
            StatusCode::UNAUTHORIZED,
        ),
        DlpChangeError::PendingFull => (
            "too many pending DLP proposals".into(),
            StatusCode::TOO_MANY_REQUESTS,
        ),
        DlpChangeError::StaleGeneration | DlpChangeError::CandidateMismatch => (
            "DLP proposal no longer matches; submit a new proposal".into(),
            StatusCode::CONFLICT,
        ),
        DlpChangeError::Integrity => (
            "DLP generation signature verification failed".into(),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    };
    auth::json_error(&message, status)
}

fn dlp_role_bearer(headers: &axum::http::HeaderMap) -> &str {
    auth::extract_bearer(headers).unwrap_or_default()
}

fn propose_response(
    state: &AppState,
    proposal: Value,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let id = proposal["proposal_id"].as_str().expect("proposal id");
    state
        .audit
        .append_outcome(
            dlp_approval::PROPOSER_PRINCIPAL,
            "propose_dlp",
            id,
            "pending",
        )
        .map_err(|_| {
            auth::json_error(
                "could not record DLP proposal",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;
    Ok(Json(proposal))
}

async fn propose_dlp(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(candidate): Json<DlpConfig>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _bindings = state.dlp_bindings.read().unwrap_or_else(|e| e.into_inner());
    let proposal = state
        .dlp
        .propose_change(
            dlp_role_bearer(&headers),
            |config| {
                *config = candidate;
                Ok(())
            },
            |candidate| key_policy_conflict(&state, candidate),
        )
        .map_err(dlp_change_error)?;
    propose_response(&state, proposal)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposedDlpRollback {
    generation: Option<u64>,
}

async fn propose_dlp_rollback(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<ProposedDlpRollback>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _bindings = state.dlp_bindings.read().unwrap_or_else(|e| e.into_inner());
    let proposal = state
        .dlp
        .propose_rollback(dlp_role_bearer(&headers), body.generation, |candidate| {
            key_policy_conflict(&state, candidate)
        })
        .map_err(dlp_change_error)?;
    propose_response(&state, proposal)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposedDlpApproval {
    candidate_hash: String,
}

async fn preview_dlp_proposal(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let id = Uuid::parse_str(&id).map_err(|_| dlp_change_error(DlpChangeError::PendingNotFound))?;
    let preview = state
        .dlp
        .preview(dlp_role_bearer(&headers), id)
        .map_err(dlp_change_error)?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(preview),
    )
        .into_response())
}

async fn approve_dlp(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ProposedDlpApproval>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let id = Uuid::parse_str(&id).map_err(|_| dlp_change_error(DlpChangeError::PendingNotFound))?;
    if body.candidate_hash.len() != 64
        || !body.candidate_hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(auth::json_error(
            "candidate_hash must be a SHA-256 hex digest",
            StatusCode::BAD_REQUEST,
        ));
    }
    let _bindings = state
        .dlp_bindings
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let actor = dlp_approval::APPROVER_PRINCIPAL;
    let target = id.to_string();
    state
        .audit
        .append_outcome(actor, "approve_dlp", &target, "requested")
        .map_err(|_| {
            auth::json_error(
                "could not record DLP approval",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;
    let mut status = state
        .dlp
        .approve(
            dlp_role_bearer(&headers),
            id,
            &body.candidate_hash,
            |candidate| key_policy_conflict(&state, candidate),
        )
        .map_err(dlp_change_error)?;
    state.metrics.dlp_policy_reloads_total.inc();
    status["audit_recorded"] = Value::Bool(
        state
            .audit
            .append_outcome(actor, "approve_dlp", &target, "success")
            .is_ok(),
    );
    Ok(Json(status))
}

fn dlp_change_response(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    action: &str,
    target: &str,
    mut status: Value,
) -> Json<Value> {
    state.metrics.dlp_policy_reloads_total.inc();
    let actor = state.admin_actor(headers);
    status["audit_recorded"] = match state
        .audit
        .append_outcome(&actor, action, target, "success")
    {
        Ok(()) => Value::Bool(true),
        Err(error) => {
            tracing::error!(%error, action, "DLP change applied, but audit append failed");
            Value::Bool(false)
        }
    };
    Json(status)
}

fn key_policy_conflict(state: &AppState, config: &DlpConfig) -> Option<String> {
    let Ok(keys) = state.auth.list_keys() else {
        return Some("could not verify existing API key policy bindings".into());
    };
    for key in keys {
        if let Some(policy) = key
            .dlp_policy
            .as_deref()
            .filter(|policy| !policy.is_empty())
        {
            if !config.policies.contains_key(policy) {
                return Some(format!(
                    "API key '{}' is assigned DLP policy '{policy}', which the new configuration removes",
                    key.id
                ));
            }
        }
    }
    None
}

fn keys_referencing_policy(state: &AppState, policy_name: &str) -> Vec<String> {
    state
        .auth
        .list_keys()
        .unwrap_or_default()
        .into_iter()
        .filter(|key| key.dlp_policy.as_deref() == Some(policy_name))
        .map(|key| key.id)
        .collect()
}

fn required_patch<T>(body: &Value, field: &str) -> Result<Option<T>, (StatusCode, Json<Value>)>
where
    T: serde::de::DeserializeOwned,
{
    match patch_field::<T>(body, field)
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
    {
        None => Ok(None),
        Some(Some(value)) => Ok(Some(value)),
        Some(None) => Err(auth::json_error(
            &format!("{field} must not be null"),
            StatusCode::BAD_REQUEST,
        )),
    }
}

async fn get_dlp(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(state.dlp.status_value())
}

async fn replace_dlp(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(config): Json<DlpConfig>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _bindings = state
        .dlp_bindings
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(conflict) = key_policy_conflict(&state, &config) {
        return Err(auth::json_error(&conflict, StatusCode::CONFLICT));
    }
    let status = state
        .dlp
        .update_engine(|current| {
            *current = config;
            Ok(())
        })
        .map_err(dlp_change_error)?;
    Ok(dlp_change_response(
        &state,
        &headers,
        "update_dlp",
        "config",
        status,
    ))
}

async fn patch_dlp(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(object) = body.as_object() else {
        return Err(auth::json_error(
            "request body must be a JSON object",
            StatusCode::BAD_REQUEST,
        ));
    };
    for key in object.keys() {
        if ![
            "mode",
            "default_policy",
            "max_scan_bytes",
            "provider_destination",
        ]
        .contains(&key.as_str())
        {
            return Err(auth::json_error(
                &format!("unknown or unsupported DLP field '{key}'"),
                StatusCode::BAD_REQUEST,
            ));
        }
    }
    let mode = required_patch::<DlpMode>(&body, "mode")?;
    let default_policy = required_patch::<String>(&body, "default_policy")?;
    let max_scan_bytes = required_patch::<usize>(&body, "max_scan_bytes")?;
    let provider_destination = patch_field::<DlpDestination>(&body, "provider_destination")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?;
    let _bindings = state
        .dlp_bindings
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let status = state
        .dlp
        .update_engine(|current| {
            if let Some(mode) = mode {
                current.mode = mode;
            }
            if let Some(default_policy) = &default_policy {
                current.default_policy = default_policy.clone();
            }
            if let Some(max_scan_bytes) = max_scan_bytes {
                if max_scan_bytes == 0 {
                    return Err("max_scan_bytes must be greater than 0".to_string());
                }
                current.max_scan_bytes = max_scan_bytes;
            }
            if let Some(destination) = provider_destination {
                current.provider_destination = destination;
            }
            Ok(())
        })
        .map_err(dlp_change_error)?;
    Ok(dlp_change_response(
        &state,
        &headers,
        "update_dlp",
        "config",
        status,
    ))
}

async fn get_dlp_policy(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let config = state.dlp.config();
    let Some(policy) = config.policies.get(&name) else {
        return Err(auth::json_error(
            "DLP policy not found",
            StatusCode::NOT_FOUND,
        ));
    };
    Ok(Json(serde_json::to_value(policy).map_err(internal)?))
}

async fn put_dlp_policy(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(name): Path<String>,
    Json(policy): Json<DlpPolicyConfig>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if name.trim().is_empty() {
        return Err(auth::json_error(
            "DLP policy name must not be empty",
            StatusCode::BAD_REQUEST,
        ));
    }
    let policy_for_update = policy;
    let _bindings = state
        .dlp_bindings
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let status = state
        .dlp
        .update_engine(|current| {
            current.policies.insert(name.clone(), policy_for_update);
            Ok(())
        })
        .map_err(dlp_change_error)?;
    Ok(dlp_change_response(
        &state,
        &headers,
        "update_dlp_policy",
        &name,
        status,
    ))
}

async fn delete_dlp_policy(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _bindings = state
        .dlp_bindings
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let config = state.dlp.config();
    if !config.policies.contains_key(&name) {
        return Err(auth::json_error(
            "DLP policy not found",
            StatusCode::NOT_FOUND,
        ));
    }
    if config.default_policy == name {
        return Err(auth::json_error(
            "cannot delete the default DLP policy",
            StatusCode::CONFLICT,
        ));
    }
    let references = keys_referencing_policy(&state, &name);
    if !references.is_empty() {
        return Err(auth::json_error(
            &format!(
                "DLP policy '{name}' is assigned to API key(s): {}",
                references.join(", ")
            ),
            StatusCode::CONFLICT,
        ));
    }
    let status = state
        .dlp
        .update_engine(|current| {
            current.policies.remove(&name);
            Ok(())
        })
        .map_err(dlp_change_error)?;
    Ok(dlp_change_response(
        &state,
        &headers,
        "delete_dlp_policy",
        &name,
        status,
    ))
}

async fn reload_dlp(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(path) = state.config_path.clone() else {
        return Err(auth::json_error(
            "gateway was started without a config file path",
            StatusCode::BAD_REQUEST,
        ));
    };
    let raw = tokio::fs::read_to_string(&path).await.map_err(|error| {
        auth::json_error(
            &format!("failed to read config: {error}"),
            StatusCode::BAD_REQUEST,
        )
    })?;
    let parsed: GatewayConfig = toml::from_str(&raw).map_err(|error| {
        auth::json_error(
            &format!("config parse failed: {error}"),
            StatusCode::BAD_REQUEST,
        )
    })?;
    let _bindings = state
        .dlp_bindings
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(conflict) = key_policy_conflict(&state, &parsed.dlp) {
        return Err(auth::json_error(&conflict, StatusCode::CONFLICT));
    }
    let candidate = parsed.dlp;
    let status = state
        .dlp
        .update_engine(|current| {
            let sentiel = current.sentiel.clone();
            *current = candidate;
            current.sentiel = sentiel;
            Ok(())
        })
        .map_err(dlp_change_error)?;
    Ok(dlp_change_response(
        &state,
        &headers,
        "reload_dlp",
        "config",
        status,
    ))
}

async fn rollback_dlp(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let generation = match body.get("generation") {
        None | Some(Value::Null) => None,
        Some(value) => Some(serde_json::from_value::<u64>(value.clone()).map_err(|_| {
            auth::json_error(
                "generation must be a non-negative integer",
                StatusCode::BAD_REQUEST,
            )
        })?),
    };
    let _bindings = state
        .dlp_bindings
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let status = state
        .dlp
        .rollback(generation, |candidate| {
            key_policy_conflict(&state, candidate)
        })
        .map_err(dlp_change_error)?;
    Ok(dlp_change_response(
        &state,
        &headers,
        "rollback_dlp",
        &generation.map_or_else(|| "previous".to_string(), |value| value.to_string()),
        status,
    ))
}

async fn list_dlp_versions(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(state.dlp.versions_value())
}

async fn simulate_dlp(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(policy) = body
        .get("policy")
        .and_then(Value::as_str)
        .filter(|policy| !policy.trim().is_empty())
    else {
        return Err(auth::json_error(
            "policy is required",
            StatusCode::BAD_REQUEST,
        ));
    };
    let direction_name = body
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("input");
    let direction = match direction_name {
        "input" => DlpDirection::Input,
        "output" => DlpDirection::Output,
        other => {
            return Err(auth::json_error(
                &format!("unknown DLP direction '{other}' (expected input or output)"),
                StatusCode::BAD_REQUEST,
            ));
        }
    };
    let Some(text) = body.get("text").and_then(Value::as_str) else {
        return Err(auth::json_error(
            "text is required",
            StatusCode::BAD_REQUEST,
        ));
    };
    let engine = state.dlp.snapshot();
    let mode = engine.policy_mode(policy);
    let scan_policy = policy.to_owned();
    let scan_direction = direction_name.to_owned();
    let mut sanitized = text.to_string();
    let worker_state = Arc::clone(&state);
    let (sanitized, outcome) = state
        .dlp_cpu
        .run(move || {
            let fields = engine.text_nlp_fields(
                &scan_policy,
                direction,
                DlpDestination::AdminSimulate,
                &sanitized,
            );
            let annotations = tokio::runtime::Handle::current()
                .block_on(worker_state.nlp_annotations(fields, &scan_direction, None));
            let outcome = engine.inspect_text_with_nlp(
                &scan_policy,
                direction,
                DlpDestination::AdminSimulate,
                "content",
                &mut sanitized,
                annotations.as_ref(),
            )?;
            Ok((sanitized, outcome))
        })
        .await
        .map_err(dlp_error_response)?;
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
    let text = if outcome.is_blocked() {
        Value::Null
    } else {
        Value::String(sanitized)
    };
    let mut response = json!({
        "policy": policy,
        "direction": direction_name,
        "mode": mode.as_str(),
        "action": outcome.action.as_str(),
        "changed": outcome.changed,
        "findings": findings,
        "text": text,
    });
    if !outcome.shadow.is_empty() {
        response["shadow"] = json!(
            outcome
                .shadow
                .iter()
                .map(|shadow| json!({
                    "policy": shadow.policy,
                    "enforced": false,
                    "findings": shadow.findings.iter().map(|finding| json!({
                        "rule": finding.rule, "field": finding.field, "count": finding.count
                    })).collect::<Vec<_>>()
                }))
                .collect::<Vec<_>>()
        );
    }
    Ok(Json(response))
}

async fn create_key(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Parsed with `patch_field`, the same helper `update_key` uses, rather
    // than `Value::as_*`. Those return `None` for a wrong-typed value, which
    // for a quota field reads as "no restriction" -- so a client that
    // stringifies its numerics (`{"rate_limit_rpm":"60"}`, which is what a
    // shell-quoted curl sends) got a key with no rate limit and no budget cap
    // at all, and a 200 to confirm it. `as u32` also truncated, so
    // `rate_limit_rpm: 4294967296` became 0 and the key rejected every
    // request forever. A value that is present but unparseable is a client
    // error, and must not be guessed at in the operator's favour.
    let allowed_tiers = patch_field::<Vec<String>>(&body, "allowed_tiers")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
        .map(|inner| inner.unwrap_or_default());
    let rate_limit_rpm = patch_field::<u32>(&body, "rate_limit_rpm")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
        .flatten();
    let monthly_budget_usd = patch_field::<f64>(&body, "monthly_budget_usd")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
        .flatten();
    let expires_at = patch_field::<u64>(&body, "expires_at")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
        .flatten();
    validate_budget(&state.config, monthly_budget_usd)?;
    let owner = match patch_field::<String>(&body, "owner")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
    {
        // Absent or null keeps the historical "default" attribution rather
        // than minting a key nobody can be billed back to.
        None | Some(None) => "default".to_owned(),
        Some(Some(owner)) if owner.trim().is_empty() => {
            return Err(auth::json_error(
                "owner must not be empty",
                StatusCode::BAD_REQUEST,
            ));
        }
        Some(Some(owner)) => owner,
    };
    let client = match patch_field::<String>(&body, "client")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
    {
        Some(inner) => inner.unwrap_or_default(),
        None => String::new(),
    };
    let dlp_policy = patch_field::<String>(&body, "dlp_policy")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
        .map(|inner| inner.filter(|value| !value.trim().is_empty()));
    let _bindings = state
        .dlp_bindings
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(Some(policy)) = &dlp_policy {
        if !state.dlp.policy_exists(policy) {
            return Err(auth::json_error(
                format!("dlp_policy '{policy}' is not defined").as_str(),
                StatusCode::BAD_REQUEST,
            ));
        }
    }
    match state.auth.create_key_with_policy(
        &owner,
        &client,
        allowed_tiers.unwrap_or_default(),
        rate_limit_rpm,
        monthly_budget_usd,
        expires_at,
        dlp_policy.flatten(),
    ) {
        Ok((key_id, raw_key)) => {
            let actor = state.admin_actor(&headers);
            let _ = state
                .audit
                .append_outcome(&actor, "create_key", &owner, "success");
            Ok(Json(json!({
                "id": key_id,
                "key": raw_key,
                "message": "Store this key securely. It will not be shown again."
            })))
        }
        Err(_) => Err(auth::json_error(
            "failed to create key",
            StatusCode::INTERNAL_SERVER_ERROR,
        )),
    }
}

async fn list_keys(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state.auth.list_keys() {
        Ok(keys) => {
            // Attach a 30-day usage rollup per key (OpenRouter-style).
            let since = unix_now().saturating_sub(30 * 86_400);
            let rollups = state
                .usage
                .summarize_blocking(Some(since), None, None)
                .await;
            let enriched: Vec<Value> = keys
                .iter()
                .map(|k| {
                    let mut v = serde_json::to_value(k).unwrap_or(Value::Null);
                    let rollup = rollups.by_key.get(&k.id);
                    v["usage_30d"] = json!({
                        "requests": rollup.map(|u| u.requests).unwrap_or(0),
                        "prompt_tokens": rollup.map(|u| u.prompt_tokens).unwrap_or(0),
                        "completion_tokens": rollup.map(|u| u.completion_tokens).unwrap_or(0),
                        "cost_usd": rollup.map(|u| u.cost_usd).unwrap_or(0.0),
                    });
                    v
                })
                .collect();
            Ok(Json(json!({"keys": enriched})))
        }
        Err(_) => Err(auth::json_error(
            "failed to list keys",
            StatusCode::INTERNAL_SERVER_ERROR,
        )),
    }
}

async fn get_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state.auth.list_keys() {
        Ok(keys) => {
            if let Some(key) = keys.into_iter().find(|k| k.id == id) {
                Ok(Json(json!(key)))
            } else {
                Err(auth::json_error("key not found", StatusCode::NOT_FOUND))
            }
        }
        Err(_) => Err(auth::json_error(
            "failed to get key",
            StatusCode::INTERNAL_SERVER_ERROR,
        )),
    }
}

/// Strictly read one optional admin-supplied field into the absent / clear /
/// set trichotomy that `AuthManager::update_key` expects.
///
/// `Value::as_*` cannot express that trichotomy: it maps a wrong-typed value to
/// `None`, which the store then assigns, so `{"monthly_budget_usd": "10.00"}`
/// -- a stringified number, exactly what a shell-quoted curl or a client that
/// stringifies numerics sends -- silently deleted the spend cap, and
/// `{"rate_limit_rpm": "60"}` deleted the rate limit, while the handler
/// answered `200 {"updated": true}`. A non-array `allowed_tiers` became an
/// empty allowlist, which the completions path reads as "every tier allowed".
/// These fields gate spend and access, so a value that is present but
/// unparseable is a client error rather than something to guess at. Parsing
/// into the target type also range-checks for free: an `rpm` above `u32::MAX`
/// used to truncate via `as u32`.
pub(crate) fn patch_field<T>(body: &Value, field: &str) -> Result<Option<Option<T>>, String>
where
    T: serde::de::DeserializeOwned,
{
    match body.get(field) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => serde_json::from_value::<T>(value.clone())
            .map(|parsed| Some(Some(parsed)))
            .map_err(|error| format!("{field} is invalid: {error}")),
    }
}

fn validate_budget(
    config: &GatewayConfig,
    cap: Option<f64>,
) -> Result<(), (StatusCode, Json<Value>)> {
    if let Some(cap) = cap {
        if !cap.is_finite() || cap < 0.0 {
            return Err(auth::json_error(
                "monthly_budget_usd must be finite and non-negative",
                StatusCode::BAD_REQUEST,
            ));
        }
        if !accounting::has_prices(config) {
            return Err(auth::json_error(
                "monthly_budget_usd requires model_prices or price_per_1k_usd",
                StatusCode::BAD_REQUEST,
            ));
        }
    }
    Ok(())
}

async fn update_key(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // An explicit null clears the allowlist, which the completions path reads
    // as "every tier allowed" -- the same state an empty array denotes.
    let allowed_tiers = patch_field::<Vec<String>>(&body, "allowed_tiers")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
        .map(|inner| inner.unwrap_or_default());
    let rate_limit_rpm = patch_field::<u32>(&body, "rate_limit_rpm")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?;
    let monthly_budget_usd = patch_field::<f64>(&body, "monthly_budget_usd")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?;
    validate_budget(&state.config, monthly_budget_usd.flatten())?;
    // `client` is a label rather than a control, and the store has no notion
    // of clearing it, so an explicit null resets it to the "-" placeholder via
    // `normalize_client` instead of erroring.
    let client = patch_field::<String>(&body, "client")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
        .map(|inner| inner.unwrap_or_default());
    // `active` and `expires_at` used to be ignored here while the API still
    // answered `{"updated": true}`, so revoking a key or setting an expiry
    // after creation was impossible without deleting the record -- which also
    // discards the key's usage history.
    let active = patch_field::<bool>(&body, "active")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
        .flatten();
    let expires_at = patch_field::<u64>(&body, "expires_at")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?;
    let dlp_policy = patch_field::<String>(&body, "dlp_policy")
        .map_err(|message| auth::json_error(&message, StatusCode::BAD_REQUEST))?
        .map(|inner| inner.filter(|value| !value.trim().is_empty()));
    let _bindings = state
        .dlp_bindings
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(Some(policy)) = &dlp_policy {
        if !state.dlp.policy_exists(policy) {
            return Err(auth::json_error(
                format!("dlp_policy '{policy}' is not defined").as_str(),
                StatusCode::BAD_REQUEST,
            ));
        }
    }
    let outcome = state.auth.update_key(
        &id,
        auth::KeyUpdate {
            client,
            allowed_tiers,
            rate_limit_rpm,
            monthly_budget_usd,
            dlp_policy,
            active,
            expires_at,
        },
    );
    match outcome {
        Ok(()) => Ok(Json(json!({"id": id, "updated": true}))),
        Err(auth::AuthError::NotFound) => {
            Err(auth::json_error("key not found", StatusCode::NOT_FOUND))
        }
        Err(_) => Err(auth::json_error(
            "failed to update key",
            StatusCode::INTERNAL_SERVER_ERROR,
        )),
    }
}

/// Verify the admin audit hash chain.
async fn verify_audit(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state.audit.verify_chain() {
        Ok(count) => Ok(Json(json!({"valid": true, "entries": count}))),
        Err(e) => Ok(Json(json!({"valid": false, "error": e}))),
    }
}

async fn delete_key(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state.auth.delete_key(&id) {
        Ok(_) => {
            // The key is gone, so its rate-limit window and accumulated spend
            // must go with it rather than lingering for the life of the process.
            state.quotas.forget(&id);
            let actor = state.admin_actor(&headers);
            let _ = state
                .audit
                .append_outcome(&actor, "delete_key", &id, "success");
            Ok(Json(json!({"message": "key deleted"})))
        }
        Err(auth::AuthError::NotFound) => {
            Err(auth::json_error("key not found", StatusCode::NOT_FOUND))
        }
        Err(_) => Err(auth::json_error(
            "failed to delete key",
            StatusCode::INTERNAL_SERVER_ERROR,
        )),
    }
}

/// Rotates a key: issues a fresh secret, returned exactly once in this
/// response, and invalidates the previous secret immediately.
async fn rotate_key(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state.auth.rotate_key(&id) {
        Ok(raw_key) => {
            let actor = state.admin_actor(&headers);
            let _ = state
                .audit
                .append_outcome(&actor, "rotate_key", &id, "success");
            Ok(Json(json!({
                "key": raw_key,
                "message": "Store this key securely. The previous key is now invalid."
            })))
        }
        Err(auth::AuthError::NotFound) => {
            Err(auth::json_error("key not found", StatusCode::NOT_FOUND))
        }
        Err(_) => Err(auth::json_error(
            "failed to rotate key",
            StatusCode::INTERNAL_SERVER_ERROR,
        )),
    }
}

/// Aggregate usage across all keys (OpenRouter-style activity dashboard).
/// Query: `window=24h|7d|30d|all` (default 30d), optional `client=`.
async fn usage_summary(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let since = window_since(params.get("window").map(String::as_str));
    // The one endpoint most in need of the blocking hop: with no `key_id`
    // filter it can aggregate all retained ledger segments.
    let summary = state
        .usage
        .summarize_blocking(since, None, params.get("client").map(|c| c.to_owned()))
        .await;
    Ok(Json(serde_json::to_value(summary).unwrap_or(Value::Null)))
}

/// Per-key usage detail: summary filtered to one key over a window.
async fn usage_key_detail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let known = state
        .auth
        .list_keys()
        .map(|keys| keys.iter().any(|k| k.id == id))
        .unwrap_or(false);
    if !known {
        return Err(auth::json_error("key not found", StatusCode::NOT_FOUND));
    }
    let since = window_since(params.get("window").map(String::as_str));
    let summary = state
        .usage
        .summarize_blocking(since, Some(id.clone()), None)
        .await;
    Ok(Json(serde_json::to_value(summary).unwrap_or(Value::Null)))
}

/// Per-client attribution rollup — which client/app consumed what.
async fn usage_clients(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let since = window_since(params.get("window").map(String::as_str));
    let summary = state.usage.summarize_blocking(since, None, None).await;
    let clients: Vec<Value> = summary
        .by_client
        .iter()
        .map(|(client, agg)| {
            json!({
                "client": client,
                "requests": agg.requests,
                "prompt_tokens": agg.prompt_tokens,
                "completion_tokens": agg.completion_tokens,
                "cost_usd": agg.cost_usd,
            })
        })
        .collect();
    Ok(Json(
        json!({"window": params.get("window").cloned().unwrap_or_else(|| "30d".into()), "clients": clients}),
    ))
}

/// Current catalog routing state: pins, active (possibly failover-promoted)
/// models, failure counters, and the full model→tier split counts.
async fn catalog_status(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(state.catalog.summary_json()))
}

/// Re-fetches the provider catalog, re-partitions tiers, applies pin
/// hysteresis, persists the snapshot, and swaps it in live.
async fn refresh_catalog(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let actor = state.admin_actor(&headers);
    match state
        .catalog
        .refresh(&state.provider, &state.config.routing)
        .await
    {
        Ok(summary) => {
            let _ = state
                .audit
                .append_outcome(&actor, "catalog_refresh", "openrouter", "success");
            Ok(Json(summary))
        }
        Err(error) => {
            let _ = state
                .audit
                .append_outcome(&actor, "catalog_refresh", "openrouter", "failure");
            Err(auth::json_error(&error, StatusCode::BAD_GATEWAY))
        }
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const TEST_COMPLETION_ADMIN: &str = "completion-test-admin";

    fn test_state(admin_key: &str) -> AppState {
        test_state_with_upstream(admin_key, "http://127.0.0.1:9".to_string())
    }

    /// [`test_state_with_upstream`] with the config adjusted before the
    /// `AppState` is assembled. Needed for anything the state builds eagerly
    /// from config -- notably the catalog router, whose snapshot is loaded in
    /// `test_state_with_upstream` itself, so mutating `config.routing` after
    /// the fact would have no effect.
    fn test_state_with(
        admin_key: &str,
        base_url: String,
        tune: impl FnOnce(&mut GatewayConfig),
    ) -> AppState {
        test_state_tuned(admin_key, base_url, tune)
    }

    /// A per-call unique scratch file under the temp dir.
    ///
    /// Uniqueness comes from a process-wide atomic counter, NOT from a
    /// wall-clock timestamp. Tests share a process and run in parallel, and
    /// `SystemTime::now()` on a coarse-granularity clock (common in
    /// containers and VMs) returns the *same* nanosecond reading to two
    /// threads that ask within the same tick. That made two tests pick the
    /// same keys file, so a key created by one test turned up in the other
    /// test's `AuthManager` and an unrelated test intermittently failed with
    /// `401 invalid API key`. A counter is race-free by construction.
    fn unique_temp_path(prefix: &str, extension: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("{prefix}_{}_{n}.{extension}", std::process::id()))
    }

    /// The keys/usage/audit files are only isolated if `unique_temp_path` is,
    /// so pin that guarantee directly instead of waiting for the suite to trip
    /// over a collision at random.
    #[test]
    fn scratch_paths_are_unique_under_concurrency() {
        use std::collections::HashSet;
        let handles: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    (0..64)
                        .map(|_| unique_temp_path("miser_test_keys", "json"))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut seen = HashSet::new();
        for handle in handles {
            for path in handle.join().expect("scratch path thread") {
                assert!(
                    seen.insert(path.clone()),
                    "unique_temp_path handed out a duplicate: {}",
                    path.display()
                );
            }
        }
        assert_eq!(seen.len(), 8 * 64);
    }

    /// [`test_state`] pointed at a live upstream base_url, for
    /// end-to-end completions tests that exercise the real request path.
    fn test_state_with_upstream(admin_key: &str, base_url: String) -> AppState {
        test_state_tuned(admin_key, base_url, |_| {})
    }

    /// The real implementation behind the two helpers above.
    fn test_state_tuned(
        admin_key: &str,
        base_url: String,
        tune: impl FnOnce(&mut GatewayConfig),
    ) -> AppState {
        let mut config: GatewayConfig = serde_json::from_value(json!({
            "host": "127.0.0.1",
            "port": 0,
            "classifier": {"mode": "heuristic"},
            "provider": {"api_key": "test-key"},
            "tiers": {
                "trivial": {"model": "test/trivial"},
                "simple": {"model": "test/simple"},
                "standard": {"model": "test/standard"},
                "hard": {"model": "test/hard"},
                "reasoning": {"model": "test/reasoning"}
            },
            "session": {"enabled": false, "ttl_seconds": 60, "max_entries": 10}
        }))
        .expect("test config parses");
        config.session.enabled = false;
        tune(&mut config);
        let keys_file = unique_temp_path("miser_test_keys", "json");
        let usage_file = unique_temp_path("miser_test_usage", "jsonl");
        let audit_file = unique_temp_path("miser_test_audit", "jsonl");
        let metrics = Arc::new(metrics::Metrics::new().unwrap());
        let dlp = Arc::new(
            DlpRuntime::new(config.dlp.clone(), Arc::clone(&metrics)).expect("dlp config compiles"),
        );
        AppState {
            config_path: None,
            classifier: create_classifier(config.classifier.clone()).unwrap(),
            dlp,
            dlp_cpu: dlp_cpu::ScanPool::new(Arc::clone(&metrics)),
            dlp_nlp: None,
            dlp_pdf: dlp_pdf::LocalPdf::new(None),
            dlp_bindings: Default::default(),
            policy: PolicyEngine::new(config.clone()),
            provider: Provider::new(ProviderConfig {
                base_url,
                api_key: Some("test".to_string()),
                ..Default::default()
            })
            .unwrap(),
            cache: Arc::new(cache::ResponseCache::new(100, 60)),
            session: Arc::new(session::SessionTracker::new(100, 60)),
            auth: Arc::new(auth::AuthManager::new(keys_file).expect("fresh test key store loads")),
            auth_attempts: Default::default(),
            metrics_key: None,
            quotas: Arc::new(auth::QuotaEnforcer::new()),
            usage: Arc::new(usage::UsageLedger::new(usage_file)),
            metrics,
            audit: Arc::new(auth::AuditLog::new(audit_file)),
            catalog: Arc::new(catalog::CatalogRouter::load_or_seed(&config)),
            semantic_cache: Arc::new(semantic_cache::SemanticCache::new(
                config.cache.max_entries,
                300,
                config.cache.semantic_candidate_threshold,
            )),
            quality_judge: None,
            admin_key: admin_key.to_string(),
            config,
        }
    }

    async fn send(
        app: Router,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        if let Some(token) = bearer {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        if body.is_some() {
            builder = builder.header("Content-Type", "application/json");
        }
        let request = match body {
            Some(b) => builder.body(Body::from(b.to_string())).unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let resp = app.oneshot(request).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json = if bytes.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(&bytes).unwrap_or(json!({}))
        };
        (status, json)
    }

    #[tokio::test]
    async fn health_endpoints_are_public() {
        let app = build_router(test_state(""));
        for uri in ["/health/live", "/health/ready"] {
            let (status, _) = send(app.clone(), "GET", uri, None, None).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
        }
    }

    /// Like [`send`] but returns the raw response for non-JSON
    /// endpoints such as `/metrics`.
    async fn send_text(
        app: Router,
        method: &str,
        uri: &str,
        bearer: &str,
    ) -> (StatusCode, String, String) {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(request).await.unwrap();
        let status = resp.status();
        let content_type = resp
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap_or_default().to_string())
            .unwrap_or_default();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            content_type,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    /// Like [`send`] but returns status, headers, and the raw body — for
    /// streaming (SSE) responses and header assertions.
    async fn send_raw(
        app: Router,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        if let Some(token) = bearer {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        if body.is_some() {
            builder = builder.header("Content-Type", "application/json");
        }
        let request = match body {
            Some(b) => builder.body(Body::from(b.to_string())).unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let resp = app.oneshot(request).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, headers, bytes.to_vec())
    }

    struct MockUpstream {
        base_url: String,
        requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl MockUpstream {
        async fn requests(&self) -> Vec<Value> {
            self.requests.lock().await.clone()
        }
    }

    impl Drop for MockUpstream {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    struct MockSentiel {
        url: String,
        events: Arc<tokio::sync::Mutex<Vec<(axum::http::HeaderMap, Value)>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockSentiel {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn spawn_mock_sentiel(status: StatusCode) -> MockSentiel {
        let events: Arc<tokio::sync::Mutex<Vec<(axum::http::HeaderMap, Value)>>> = Arc::default();
        let capture = Arc::clone(&events);
        let app = Router::new().route(
            "/api/events",
            post(
                move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                    let capture = Arc::clone(&capture);
                    async move {
                        capture.lock().await.push((headers, body));
                        (status, Json(json!({"id": "mock-event"})))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("localhost:0")
            .await
            .expect("bind mock sentiel");
        let address = listener.local_addr().expect("sentiel addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        MockSentiel {
            url: format!("http://{address}"),
            events,
            handle,
        }
    }

    async fn wait_for_sentiel_event(sentiel: &MockSentiel) -> (axum::http::HeaderMap, Value) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = sentiel.events.lock().await.first().cloned() {
                return event;
            }
            assert!(
                Instant::now() < deadline,
                "no DLP event arrived at mock Sentiel within 3s"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Local mock `/chat/completions` upstream. Captures every request
    /// body and replies after `delay`: the fixed
    /// (`content_type`, `body_text`) pair when given, otherwise an
    /// OpenAI-style completion echoing the request's `model` — so
    /// assertions can verify the gateway's tier-model rewrite round-trip.
    async fn spawn_mock_upstream(
        delay: Duration,
        status: StatusCode,
        content_type: &'static str,
        body_text: Option<String>,
    ) -> MockUpstream {
        spawn_mock_upstream_inner(
            delay,
            status,
            content_type,
            body_text,
            MockBehaviour::default(),
        )
        .await
    }

    /// As [`spawn_mock_upstream`], but every call from the `fail_from_call`-th
    /// onwards answers `503`. Lets a test make the *first* upstream call succeed
    /// and a later one -- a quality-gate escalation -- fail.
    async fn spawn_mock_upstream_failing_after(
        first_calls: u64,
        content_type: &'static str,
        body_text: Option<String>,
    ) -> MockUpstream {
        spawn_mock_upstream_inner(
            Duration::ZERO,
            StatusCode::OK,
            content_type,
            body_text,
            MockBehaviour {
                fail_from_call: Some(first_calls),
                tag_calls: false,
            },
        )
        .await
    }

    /// As [`spawn_mock_upstream`], but every reply also carries a distinct
    /// `x-request-id: mock-call-<n>`. That header is on the gateway's
    /// allow-list of pass-through response headers, so it makes the identity of
    /// the upstream call visible to the client -- which is how a test can tell
    /// whose headers accompany an escalated body.
    async fn spawn_mock_upstream_tagged(
        delay: Duration,
        status: StatusCode,
        content_type: &'static str,
        body_text: Option<String>,
    ) -> MockUpstream {
        spawn_mock_upstream_inner(
            delay,
            status,
            content_type,
            body_text,
            MockBehaviour {
                fail_from_call: None,
                tag_calls: true,
            },
        )
        .await
    }

    #[derive(Clone, Copy, Default)]
    struct MockBehaviour {
        /// Answer 503 from this call index onwards.
        fail_from_call: Option<u64>,
        /// Stamp a per-call `x-request-id`.
        tag_calls: bool,
    }

    async fn spawn_mock_upstream_inner(
        delay: Duration,
        status: StatusCode,
        content_type: &'static str,
        body_text: Option<String>,
        behaviour: MockBehaviour,
    ) -> MockUpstream {
        let requests: Arc<tokio::sync::Mutex<Vec<Value>>> = Arc::default();
        let call_index = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let fixed_body = body_text;
        let capture_for_handler = Arc::clone(&requests);
        let counter_for_handler = Arc::clone(&call_index);
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<Value>| {
                let capture = Arc::clone(&capture_for_handler);
                let counter = Arc::clone(&counter_for_handler);
                let fixed_body = fixed_body.clone();
                async move {
                    let model = body
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let call = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    capture.lock().await.push(body);
                    tokio::time::sleep(delay).await;
                    if behaviour.fail_from_call.is_some_and(|from| call >= from) {
                        let payload = json!({
                            "error": {"message": "upstream unavailable", "code": 503}
                        })
                        .to_string();
                        let mut headers = axum::http::HeaderMap::new();
                        headers.insert(
                            axum::http::header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        );
                        return (StatusCode::SERVICE_UNAVAILABLE, headers, payload);
                    }
                    let text = fixed_body.unwrap_or_else(|| {
                        serde_json::to_string(&json!({
                            "id": "mock-completion",
                            "object": "chat.completion",
                            "model": model,
                            "choices": [{
                                "index": 0,
                                "finish_reason": "stop",
                                "message": {"role": "assistant", "content": "mock reply"}
                            }],
                            "usage": {"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8}
                        }))
                        .unwrap()
                    });
                    let mut headers = axum::http::HeaderMap::new();
                    headers.insert(
                        axum::http::header::CONTENT_TYPE,
                        HeaderValue::from_static(content_type),
                    );
                    if behaviour.tag_calls {
                        headers.insert(
                            "x-request-id",
                            HeaderValue::from_str(&format!("mock-call-{call}")).unwrap(),
                        );
                    }
                    (status, headers, text)
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let models_app = app.route(
            "/models",
            get(|| async { Json(json!({"data":[{"id":"mock-a"},{"id":"mock-b"}]})) }),
        );
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, models_app).await;
        });
        MockUpstream {
            base_url: format!("http://{addr}"),
            requests,
            handle,
        }
    }

    /// The transport-level escalation failure. A 5xx from the escalated call is
    /// reported to the failover counter; a connection that never completed had
    /// no arm at all. So a model that reliably dies on escalated requests could
    /// never accumulate the `failover_threshold` failures it needed -- the exact
    /// opposite of the intent recorded on the status path, and the more likely
    /// failure in practice, since mid-flight connection death is common on long
    /// generations.
    #[tokio::test]
    async fn an_escalation_that_never_completes_is_reported_to_the_failover_counter() {
        // A raw listener, because the transport failure cannot be produced
        // through an HTTP handler: answer the first call normally, then drop
        // the second connection without a response.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let served = Arc::new(std::sync::atomic::AtomicU64::new(0));
        {
            let served = Arc::clone(&served);
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        return;
                    };
                    let call = served.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::spawn(async move {
                        if call >= 1 {
                            // Transport failure: hang up mid-request.
                            drop(sock);
                            return;
                        }
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let mut buf = [0u8; 8192];
                        let mut seen = Vec::new();
                        loop {
                            let Ok(n) = sock.read(&mut buf).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            seen.extend_from_slice(&buf[..n]);
                            if seen.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        let payload = json!({
                            "id": "mock",
                            "object": "chat.completion",
                            "model": "mock/model",
                            "choices": [{"index":0,"finish_reason":"stop",
                                "message":{"role":"assistant","content":"ok"}}],
                            "usage": {"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}
                        })
                        .to_string()
                        .into_bytes();
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&payload).await;
                        let _ = sock.flush().await;
                    });
                }
            });
        }

        let app = build_router(test_state_with("secret-admin", base_url, |config| {
            config.routing.mode = miser_types::RoutingMode::Catalog;
            config.routing.failover_threshold = 1;
            config.routing.cache_path = Some(
                unique_temp_path("miser_test_catalog_transport", "json")
                    .display()
                    .to_string(),
            );
            config.quality.enabled = true;
            config.quality.minimum_score = 0.99;
            config.quality.escalate_on_failure = true;
        }));

        let (status, _, body) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some("secret-admin"),
            Some(json!({"model":"auto","messages":[{"role":"user","content":"hi"}]})),
        )
        .await;
        // The first call succeeded, so the client is served that answer; the
        // escalation's failure is invisible to the client either way.
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            served.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "the gate should have escalated, and the retry should have dropped"
        );

        let (status, _, body) =
            send_raw(app, "GET", "/admin/catalog", Some("secret-admin"), None).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let catalog: Value = serde_json::from_slice(&body).unwrap();
        let simple = catalog["tiers"]
            .as_array()
            .expect("tiers array")
            .iter()
            .find(|tier| tier["tier"] == json!("simple"))
            .expect("simple tier present")
            .clone();
        assert_eq!(
            simple["consecutive_failures"],
            json!(1),
            "a dropped escalation must count against the escalated tier, \
             otherwise that model can never be retired: {simple}"
        );
    }

    /// Regression: the checked-in 30s default `request_timeout_ms` 408'd
    /// legitimate non-streaming completions. Measured hard-tier
    /// generations ran 8-30s upstream alone, before classification and
    /// the quality judge added more latency, so real `model: "auto"`
    /// traffic routinely crossed 30s and died with
    /// `{"error":{"message":"request timed out"}}`. The default must
    /// leave headroom for slow providers; deployments still lower it via
    /// `request_timeout_ms`.
    // The assert is intentionally constant: it pins a compile-time
    // constant, which is exactly the regression it guards.
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn default_request_timeout_leaves_room_for_slow_generation() {
        assert!(
            DEFAULT_REQUEST_TIMEOUT_MS >= 120_000,
            "DEFAULT_REQUEST_TIMEOUT_MS = {DEFAULT_REQUEST_TIMEOUT_MS}ms is low enough to 408 real LLM completions"
        );
    }

    /// End-to-end `auto` completion against a live slow upstream: the
    /// tier model is rewritten into the upstream request, the routing
    /// headers and served model agree, and a multi-second generation
    /// completes under the default timeout instead of 408ing.
    #[tokio::test]
    async fn auto_completion_survives_slow_generation_end_to_end() {
        let upstream = spawn_mock_upstream(
            Duration::from_millis(1500),
            StatusCode::OK,
            "application/json",
            None,
        )
        .await;
        let app = build_router(test_state_with_upstream(
            TEST_COMPLETION_ADMIN,
            upstream.base_url.clone(),
        ));
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hello"}]});

        let started = Instant::now();
        let (status, headers, bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(payload),
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            elapsed >= Duration::from_millis(1500),
            "returned in {elapsed:?}; the slow upstream was not waited out"
        );

        let body: Value = serde_json::from_slice(&bytes).expect("200 completion body must be JSON");
        let served_model = body["model"].as_str().unwrap_or_default().to_owned();
        assert!(
            served_model.starts_with("test/"),
            "served model should be the tier model, got {served_model:?}"
        );
        assert_eq!(
            headers.get("x-miser-model").and_then(|v| v.to_str().ok()),
            Some(served_model.as_str()),
            "x-miser-model must agree with the served model"
        );
        assert!(
            headers.get("x-miser-classifier").is_some(),
            "routing diagnostics headers are part of the response contract"
        );

        let requests = upstream.requests().await;
        assert_eq!(requests.len(), 1, "upstream should see exactly one request");
        assert_eq!(
            requests[0].get("model").and_then(Value::as_str),
            Some(served_model.as_str()),
            "upstream must receive the tier model, never 'auto'"
        );
    }

    #[tokio::test]
    async fn jev_routing_metadata_describes_the_first_decision() {
        let evaluator = Router::new().route(
            "/evaluate",
            post(|| async {
                Json(json!({"answers": {
                    "tier": {"type":"choice","choice":"trivial","confidence":0.99},
                    "task": {"type":"choice","choice":"coding"},
                    "reasoning_effort": {"type":"choice","choice":"medium"}
                }}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let jev_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, evaluator).await.unwrap() });

        for (stream, tools, quality, served_tier, floor) in [
            (true, true, false, "standard", "tools_declared"),
            (false, false, false, "simple", "session_continuity"),
            (false, true, true, "hard", "tools_declared"),
        ] {
            let upstream = if stream {
                spawn_mock_upstream(
                    Duration::ZERO,
                    StatusCode::OK,
                    "text/event-stream",
                    Some(
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"content\":\"mock reply\"}}]}\n\n",
                            "data: [DONE]\n\n",
                        )
                        .into(),
                    ),
                )
                .await
            } else {
                spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await
            };
            let state =
                test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
                    config.classifier.mode = miser_types::ClassifierMode::Jev;
                    config.classifier.jev.enabled = true;
                    config.classifier.jev.base_url = jev_url.clone();
                    config.classifier.jev.model = "jev-test".into();
                    config.classifier.jev.api_key = Some("test-key".into());
                    config.model_prices.insert(
                        config.classifier.jev.model.clone(),
                        miser_types::ModelPrice {
                            input_usd_per_million: 1.0,
                            output_usd_per_million: 1.0,
                        },
                    );
                    config.session.enabled = true;
                    config.quality.enabled = quality;
                    config.quality.minimum_score = 0.99;
                    config.quality.escalate_on_failure = quality;
                });
            let mut request = json!({
                "model":"auto", "user":"fixture", "stream":stream,
                "messages":[{"role":"user","content":"hi"}]
            });
            let seed = session::session_key(
                &serde_json::from_value(request.clone()).unwrap(),
                ADMIN_KEY_ATTRIBUTION_ID,
            )
            .unwrap();
            state.session.update(&seed, ComplexityTier::Simple);
            if tools {
                request["tools"] = json!([{"type":"function","function":{"name":"noop"}}]);
            }
            let (status, headers, body) = send_raw(
                build_router(state),
                "POST",
                "/v1/chat/completions",
                Some(TEST_COMPLETION_ADMIN),
                Some(request),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            assert_eq!(
                response_header(&headers, "x-miser-classified-tier"),
                Some("trivial")
            );
            assert_eq!(response_header(&headers, "x-miser-classifier"), Some("jev"));
            assert_eq!(response_header(&headers, "x-miser-task"), Some("coding"));
            assert_eq!(
                response_header(&headers, "x-miser-reasoning-effort"),
                Some("medium")
            );
            assert_eq!(response_header(&headers, "x-miser-tier-floor"), Some(floor));
            assert_eq!(response_header(&headers, "x-miser-tier"), Some(served_tier));
            if quality {
                assert_eq!(response_header(&headers, "x-miser-escalated"), Some("true"));
            }
            let requests = upstream.requests().await;
            assert_eq!(requests.len(), if quality { 2 } else { 1 });
            for request in requests {
                assert!(request.get("reasoning_effort").is_none());
                assert!(request.get("reasoning").is_none());
            }
        }
        server.abort();
    }

    /// A request that carries `tools` must never be answered from the
    /// semantic cache.
    ///
    /// The cache embeds only `messages[].content` and its equivalence judge
    /// compares only the last user message, so neither can see that two
    /// requests carry different tool contracts. A tool-less response holds no
    /// `tool_calls`, so serving it to an agentic request leaves the client's
    /// loop with nothing to dispatch -- and because the cache answers before
    /// classification, the tool-capable tier floor in `effective_tier` is
    /// never consulted either.
    #[tokio::test]
    async fn tool_bearing_request_is_not_served_from_the_semantic_cache() {
        let upstream = spawn_mock_upstream(
            Duration::from_millis(0),
            StatusCode::OK,
            "application/json",
            None,
        )
        .await;
        let mut state = test_state_with_upstream(TEST_COMPLETION_ADMIN, upstream.base_url.clone());
        state.config.cache.semantic_enabled = true;
        let app = build_router(state);

        // Warm the semantic cache with a tool-less request.
        let tool_less = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "what is the weather in Paris"}]
        });
        let (status, _, body) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(tool_less),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

        // Byte-identical prompt text, but the client now offers a tool it
        // expects the model to call.
        let with_tool = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "what is the weather in Paris"}],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "parameters": {
                        "type": "object",
                        "properties": {"city": {"type": "string"}}
                    }
                }
            }]
        });
        let (status, headers, body) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(with_tool),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

        assert_eq!(
            headers.get("x-miser-cache").and_then(|v| v.to_str().ok()),
            Some("miss"),
            "a tool-bearing request must not be answered from the semantic cache"
        );

        let requests = upstream.requests().await;
        assert_eq!(
            requests.len(),
            2,
            "the tool-bearing request must reach the upstream, not the cache"
        );
        assert!(
            requests[1].get("tools").is_some(),
            "the tool schema must be forwarded upstream"
        );
    }

    /// The mirror of the test above: excluding tool-bearing requests must not
    /// disable the semantic cache. This path had no end-to-end coverage at
    /// all, so it could have been broken -- or excluded wholesale by a
    /// regression -- without any test noticing.
    ///
    /// A semantic hit must never cross an API-key boundary. The cache is
    /// process-global and its similarity is computed over message text only, so
    /// two tenants asking *nearly* the same question matched each other at 0.96
    /// while their system prompts -- the part that says whose data the answer is
    /// about -- were outvoted by the shared question. One tenant's answer, built
    /// under its own system prompt, was then served to another, and the second
    /// request never reached the provider at all.
    ///
    /// The exact cache does not have this problem: its key hashes the whole
    /// request body, so a hit there is a byte-identical request.
    #[tokio::test]
    async fn a_semantic_hit_never_crosses_api_keys() {
        let upstream = spawn_mock_upstream(
            Duration::from_millis(0),
            StatusCode::OK,
            "application/json",
            None,
        )
        .await;
        let mut state = test_state_with_upstream("", upstream.base_url.clone());
        state.config.cache.semantic_enabled = true;
        let tenant_a = state
            .auth
            .create_key_with_quotas("acmecorp", "-", vec![], None, None, None)
            .unwrap();
        let tenant_b = state
            .auth
            .create_key_with_quotas("globex", "-", vec![], None, None, None)
            .unwrap();
        let similarity_threshold = state.config.cache.similarity_threshold;
        let app = build_router(state);

        // A long shared question, so the shared text dominates the cosine and
        // the differing system prompts do not save us -- which is the realistic
        // case, and why the similarity score is not a security boundary.
        let question = "summarise the quarterly reconciliation discrepancies we found across \
                        the three payment processors we integrate with, and explain which of \
                        them are ordinary timing differences between the acquiring bank and our \
                        own ledger rather than genuinely lost or duplicated transactions, \
                        including whether any of them require a refund or a chargeback and \
                        what evidence our finance team should pull before deciding";
        // Assert the premise explicitly: this test is only meaningful if the two
        // prompts really are similar enough that the *only* thing stopping the
        // second from being served the first's answer is the tenant boundary.
        let a_only = semantic_cache::embed_prompt(
            "You are AcmeCorp billing support. Customer 4471 owes $12,400. summarise the quarterly reconciliation discrepancies we found across the three payment processors we integrate with, and explain which of them are ordinary timing differences between the acquiring bank and our own ledger rather than genuinely lost or duplicated transactions, including whether any of them require a refund or a chargeback and what evidence our finance team should pull before deciding ",
        );
        let b_only = semantic_cache::embed_prompt(
            "Be brief. summarise the quarterly reconciliation discrepancies we found across the three payment processors we integrate with, and explain which of them are ordinary timing differences between the acquiring bank and our own ledger rather than genuinely lost or duplicated transactions, including whether any of them require a refund or a chargeback and what evidence our finance team should pull before deciding ",
        );
        let cosine = |x: &[f32], y: &[f32]| {
            let dot: f32 = x.iter().zip(y).map(|(a, b)| a * b).sum();
            let mx: f32 = x.iter().map(|a| a * a).sum::<f32>().sqrt();
            let my: f32 = y.iter().map(|b| b * b).sum::<f32>().sqrt();
            dot / (mx * my)
        };
        assert!(
            cosine(&a_only, &b_only) > similarity_threshold,
            "test premise: the two prompts must clear the {} similarity bar ({:.3}), \
             otherwise this test proves nothing",
            similarity_threshold,
            cosine(&a_only, &b_only)
        );
        let from_a = json!({
            "model": "auto",
            "messages": [
                {"role": "system", "content": "You are AcmeCorp billing support. Customer 4471 owes $12,400."},
                {"role": "user", "content": question}
            ]
        });
        let (status, body) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&tenant_a),
            Some(from_a),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            upstream.requests().await.len(),
            1,
            "the first request must reach the provider"
        );

        // A near-identical question under a different tenant and a different
        // system prompt. Whitespace differs so the exact cache misses.
        let from_b = json!({
            "model": "auto",
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": question.replace("summarise", "summarise  ")}
            ]
        });
        let (status, headers, body) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&tenant_b),
            Some(from_b),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            headers.get("x-miser-cache").and_then(|v| v.to_str().ok()),
            Some("miss"),
            "another tenant's cached answer must never be served: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            upstream.requests().await.len(),
            2,
            "the second tenant's own request must reach the provider"
        );
    }

    /// The positive control: the same key asking a near-identical question is
    /// still served from the cache. Partitioning must not have turned the
    /// semantic cache off.
    #[tokio::test]
    async fn a_semantic_hit_still_fires_within_one_api_key() {
        let upstream = spawn_mock_upstream(
            Duration::from_millis(0),
            StatusCode::OK,
            "application/json",
            None,
        )
        .await;
        let mut state = test_state_with_upstream("", upstream.base_url.clone());
        state.config.cache.semantic_enabled = true;
        let key = state
            .auth
            .create_key_with_quotas("solo", "-", vec![], None, None, None)
            .unwrap();
        let app = build_router(state);

        for (attempt, content) in [
            "what is the weather in paris",
            "what  is  the  weather  in  paris",
        ]
        .iter()
        .enumerate()
        {
            let (status, headers, body) = send_raw(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(&key),
                Some(json!({
                    "model": "auto",
                    "messages": [{"role": "user", "content": content}]
                })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "attempt {attempt}: {}",
                String::from_utf8_lossy(&body)
            );
            let cache = headers.get("x-miser-cache").and_then(|v| v.to_str().ok());
            if attempt == 0 {
                assert_eq!(cache, Some("miss"), "{}", String::from_utf8_lossy(&body));
            } else {
                assert_eq!(
                    cache,
                    Some("hit-semantic"),
                    "the same key must still get a semantic hit: {}",
                    String::from_utf8_lossy(&body)
                );
            }
        }
        assert_eq!(upstream.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn semantic_cache_keeps_context_and_attributes_the_served_model() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let mut state = test_state_with_upstream("", upstream.base_url.clone());
        state.config.cache.semantic_enabled = true;
        let key = state
            .auth
            .create_key_with_quotas("tenant", "client", vec![], None, None, None)
            .unwrap();
        let ledger = Arc::clone(&state.usage);
        let app = build_router(state);
        for (system, prompt, expected) in [
            ("Original context", "compare apples and pears", "miss"),
            ("Original context", "compare apples and pears", "hit-exact"),
            (
                "Original context",
                "compare  apples and pears",
                "hit-semantic",
            ),
            ("Other context", "compare  apples and pears", "miss"),
            ("Original context", "compare pears and apples", "miss"),
        ] {
            let (status, headers, _) = send_raw(app.clone(), "POST", "/v1/chat/completions", Some(&key), Some(json!({
                "model": "auto", "messages": [{"role": "system", "content": system}, {"role": "user", "content": prompt}]
            }))).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(response_header(&headers, "x-miser-cache"), Some(expected));
        }
        assert_eq!(upstream.requests().await.len(), 3);
        let usage = ledger.summarize(None, None, None);
        assert_eq!(usage.requests, 5);
        assert!(
            !usage.by_model.contains_key("auto"),
            "cache hits must be attributed to the served model"
        );
    }

    /// Exact matching misses the whitespace rewrite; semantic matching may serve it.
    #[tokio::test]
    async fn tool_less_rewrite_is_served_from_the_semantic_cache() {
        let upstream = spawn_mock_upstream(
            Duration::from_millis(0),
            StatusCode::OK,
            "application/json",
            None,
        )
        .await;
        let mut state = test_state_with_upstream(TEST_COMPLETION_ADMIN, upstream.base_url.clone());
        state.config.cache.semantic_enabled = true;
        let app = build_router(state);

        let original = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "what is the weather in paris"}]
        });
        let (status, _, body) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(original),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

        let rewritten = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "what  is  the  weather  in  paris"}]
        });
        let (status, headers, body) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(rewritten),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

        assert_eq!(
            headers.get("x-miser-cache").and_then(|v| v.to_str().ok()),
            Some("hit-semantic"),
            "an equivalent tool-less rewrite must still be served from the cache"
        );
        for header in [
            "x-miser-classified-tier",
            "x-miser-task",
            "x-miser-reasoning-effort",
            "x-miser-tier-floor",
        ] {
            assert!(!headers.contains_key(header), "cache hit exposed {header}");
        }
        assert_eq!(
            upstream.requests().await.len(),
            1,
            "the rewrite must not have reached the upstream"
        );
    }

    fn attach_mock_judge(state: &mut AppState, remote: &MockUpstream, credential: &str) {
        let config = miser_types::ClassifierEndpointConfig {
            enabled: true,
            model: "test/judge".into(),
            base_url: remote.base_url.clone(),
            api_key: None,
            path: Some("/chat/completions".into()),
            timeout_ms: 1000,
            extra: Default::default(),
        };
        state.quality_judge = Some(judge::QualityJudge::new(&config, credential.into()));
        state.config.model_prices.insert(
            config.model,
            miser_types::ModelPrice {
                input_usd_per_million: 0.1,
                output_usd_per_million: 0.0,
            },
        );
    }

    #[tokio::test]
    async fn judge_outage_is_reported_and_an_oversized_prompt_stays_local() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let remote = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::SERVICE_UNAVAILABLE,
            "application/json",
            None,
        )
        .await;
        for credential in ["fixture-judge-key", ""] {
            let mut state =
                test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
                    config.cache.enabled = false;
                    config.quality.enabled = true;
                    config.quality.escalate_on_failure = false;
                });
            attach_mock_judge(&mut state, &remote, credential);
            let app = build_router(state);
            let prompts = if credential.is_empty() {
                vec!["hello".to_owned()]
            } else {
                vec!["hello".to_owned(), "é".repeat(3001)]
            };
            for prompt in prompts {
                let (status, headers, _) = send_raw(
                    app.clone(),
                    "POST",
                    "/v1/chat/completions",
                    Some(TEST_COMPLETION_ADMIN),
                    Some(user_prompt(&prompt)),
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(response_header(&headers, "x-miser-judge"), Some("degraded"));
            }
            let (status, _, counters) =
                send_text(app.clone(), "GET", "/metrics", TEST_COMPLETION_ADMIN).await;
            assert_eq!(status, StatusCode::OK);
            let (expected_calls, skips) = if credential.is_empty() {
                (0, "missing_key")
            } else {
                (1, "input_limit")
            };
            assert!(
                counters.contains(&format!(
                    "miser_judge_skips_total{{kind=\"quality\",outcome=\"{skips}\"}} 1"
                )),
                "{counters}"
            );
            if expected_calls == 1 {
                assert!(
                    counters.contains(
                        "miser_judge_calls_total{kind=\"quality\",outcome=\"http_error\"} 1"
                    ),
                    "{counters}"
                );
            }
            let (status, summary) = send(
                app,
                "GET",
                "/admin/usage/summary",
                Some(TEST_COMPLETION_ADMIN),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(summary["judge_calls"], expected_calls);
        }
        let calls = remote.requests().await;
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0]["state"]["request"]
                .as_str()
                .unwrap()
                .starts_with("Task: hello")
        );
    }

    #[tokio::test]
    async fn semantic_judge_charges_its_key_even_on_a_cache_hit_and_respects_the_remaining_budget()
    {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let judge_cost = 0.00085;
        let result = json!({"answers":{"equivalence":{"choice":"equivalent"}}, "usage":{"input_tokens":30,"output_tokens":2,"cost":judge_cost}});
        let remote = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "application/json",
            Some(result.to_string()),
        )
        .await;
        let mut state =
            test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
                config.cache.enabled = true;
                config.cache.semantic_enabled = true;
                config.quality.enabled = false;
                config.price_per_1k_usd = Some(0.001);
            });
        attach_mock_judge(&mut state, &remote, "fixture-judge-key");
        // Leave enough balance for the conservative chat reservation, but
        // not a third remote equivalence check after the billed cache hit.
        state
            .config
            .model_prices
            .get_mut("test/judge")
            .unwrap()
            .input_usd_per_million = 0.25;
        let (id, key) = state
            .auth
            .create_key_full("tenant", "cli", vec![], None, Some(0.001), None)
            .unwrap();
        let app = build_router(state);
        for (separator, cache, judge) in [
            (" ", "miss", Some("not-run")),
            ("  ", "hit-semantic", Some("judged")),
            ("   ", "miss", Some("degraded")),
        ] {
            let mut request =
                user_prompt(&["what", "is", "the", "weather", "in", "paris"].join(separator));
            request["max_tokens"] = json!(8);
            let (status, headers, body) = send_raw(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(&key),
                Some(request),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            assert_eq!(response_header(&headers, "x-miser-cache"), Some(cache));
            assert_eq!(response_header(&headers, "x-miser-judge"), judge);
        }
        assert_eq!(upstream.requests().await.len(), 2);
        assert_eq!(remote.requests().await.len(), 1);
        let (status, summary) = send(
            app,
            "GET",
            "/admin/usage/summary",
            Some(TEST_COMPLETION_ADMIN),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(summary["requests"], 3);
        assert_eq!(summary["judge_calls"], 1);
        assert_eq!(summary["by_key"][id.as_str()]["judge_calls"], 1);
        let judge = &summary["by_model"]["test/judge"];
        assert_eq!(judge["requests"], 0);
        assert_eq!(judge["cost_usd"], judge_cost);
        assert_eq!(judge["prompt_tokens"], 30);
        assert_eq!(judge["completion_tokens"], 2);
    }

    fn attach_classifier_jev(config: &mut GatewayConfig, remote: &MockUpstream) {
        config.classifier.mode = miser_types::ClassifierMode::Jev;
        config.classifier.jev = miser_types::ClassifierEndpointConfig {
            enabled: true,
            model: "test/jev-classifier".into(),
            base_url: remote.base_url.clone(),
            api_key: Some("fixture-jev-key".into()),
            path: Some("/chat/completions".into()),
            timeout_ms: 1000,
            extra: Default::default(),
        };
        config.model_prices.insert(
            config.classifier.jev.model.clone(),
            miser_types::ModelPrice {
                input_usd_per_million: 0.10,
                output_usd_per_million: 0.0,
            },
        );
    }

    #[tokio::test]
    async fn classifier_jev_charges_the_key_once_and_skips_when_its_budget_is_insufficient() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let billed = 0.004;
        let reply = json!({
            "answers": {"tier": {"choice": "simple", "confidence": 0.95}},
            "usage": {"input_tokens": 40, "output_tokens": 6, "cost": billed}
        });
        let remote = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "application/json",
            Some(reply.to_string()),
        )
        .await;
        let state = test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
            attach_classifier_jev(config, &remote);
            config.cache.enabled = true;
            config.cache.semantic_enabled = false;
            config.quality.enabled = false;
            config.price_per_1k_usd = Some(0.001);
        });
        let (id, key) = state
            .auth
            .create_key_full("tenant", "cli", vec![], None, Some(0.0042), None)
            .unwrap();
        let app = build_router(state);
        for (prompt, cache, judge, classifier) in [
            ("hello", "miss", "judged", Some("jev")),
            ("hello", "hit-exact", "not-run", None),
            ("hi", "miss", "degraded", Some("heuristic")),
        ] {
            let mut request = user_prompt(prompt);
            request["max_tokens"] = json!(8);
            let (status, headers, body) = send_raw(
                app.clone(),
                "POST",
                metrics::COMPLETIONS_ROUTE,
                Some(&key),
                Some(request),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            assert_eq!(response_header(&headers, "x-miser-cache"), Some(cache));
            assert_eq!(response_header(&headers, "x-miser-judge"), Some(judge));
            assert_eq!(response_header(&headers, "x-miser-classifier"), classifier);
        }
        assert_eq!(remote.requests().await.len(), 1);
        assert_eq!(upstream.requests().await.len(), 2);
        let (status, summary) = send(
            app.clone(),
            "GET",
            "/admin/usage/summary",
            Some(TEST_COMPLETION_ADMIN),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(summary["requests"], 3);
        assert_eq!(summary["judge_calls"], 1);
        assert_eq!(summary["by_key"][id.as_str()]["judge_calls"], 1);
        let classifier = &summary["by_model"]["test/jev-classifier"];
        assert_eq!(classifier["cost_usd"], billed);
        assert_eq!(classifier["prompt_tokens"], 40);
        assert_eq!(classifier["completion_tokens"], 6);
        let (_, _, metrics) = send_text(app, "GET", "/metrics", TEST_COMPLETION_ADMIN).await;
        assert!(
            metrics
                .contains("miser_judge_skips_total{kind=\"classification\",outcome=\"budget\"} 1")
        );
    }

    #[tokio::test]
    async fn each_classifier_attempt_settles_even_when_generation_fails() {
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::SERVICE_UNAVAILABLE,
            "application/json",
            None,
        )
        .await;
        let remote = spawn_mock_upstream(
            Duration::ZERO, StatusCode::OK, "application/json",
            Some(json!({"answers":{"tier_is_right":{"noul":0.99}},"usage":{"input_tokens":30,"output_tokens":2}}).to_string()),
        ).await;
        let state = test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
            attach_classifier_jev(config, &remote);
            config.classifier.cascade.enabled = true;
            config.classifier.cascade.verify_below = 1.0;
            config.cache.enabled = false;
            config.price_per_1k_usd = Some(0.001);
        });
        let (id, key) = state
            .auth
            .create_key_full("tenant", "cli", vec![], None, Some(1.0), None)
            .unwrap();
        let app = build_router(state);
        let (status, headers, _) = send_raw(
            app.clone(),
            "POST",
            metrics::COMPLETIONS_ROUTE,
            Some(&key),
            Some(user_prompt("hello")),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        // The primary evaluation had no tier verdict; subsequent verification
        // was valid, but cannot hide the earlier degradation.
        assert_eq!(response_header(&headers, "x-miser-judge"), Some("degraded"));
        let calls = remote.requests().await;
        assert_eq!(calls.len(), 2);
        assert!(calls[0]["questions"].get("tier").is_some());
        assert!(calls[1]["questions"].get("tier_is_right").is_some());
        let (status, summary) = send(
            app.clone(),
            "GET",
            "/admin/usage/summary",
            Some(TEST_COMPLETION_ADMIN),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(summary["by_key"][id.as_str()]["judge_calls"], 2);
        let classifier = &summary["by_model"]["test/jev-classifier"];
        assert_eq!(classifier["prompt_tokens"], 60);
        assert_eq!(classifier["completion_tokens"], 4);
        assert!((classifier["cost_usd"].as_f64().unwrap() - 6e-6).abs() < 1e-12);
        let (_, _, metrics) = send_text(app, "GET", "/metrics", TEST_COMPLETION_ADMIN).await;
        assert!(metrics.contains(
            "miser_judge_calls_total{kind=\"classification\",outcome=\"invalid_response\"} 1"
        ));
        assert!(
            metrics.contains("miser_judge_calls_total{kind=\"verification\",outcome=\"ok\"} 1")
        );
    }

    #[tokio::test]
    async fn judge_status_survives_streaming_and_dlp_short_circuits() {
        let remote = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::UNAUTHORIZED,
            "application/json",
            Some(
                json!({"error": {"message": "invalid test credential"}, "usage": {"cost": 0.001}})
                    .to_string(),
            ),
        )
        .await;
        let secret = "SYNTHETIC-BLOCK-MARKER";
        for blocked in [false, true] {
            let sse = sse_chat_body(&[if blocked { secret } else { "mock reply" }]);
            let upstream = spawn_mock_upstream(
                Duration::ZERO,
                StatusCode::OK,
                "text/event-stream",
                Some(sse),
            )
            .await;
            let state = test_state_with(
                TEST_COMPLETION_ADMIN,
                upstream.base_url.clone(),
                |config| {
                    attach_classifier_jev(config, &remote);
                    config.dlp = dlp_config(
                        "enforce",
                        "both",
                        json!({
                            "both": {
                                "direction": "both",
                                "on_match": "block",
                                "rules": {"fixture": {"pattern": secret, "action": "block", "severity": "critical"}}
                            }
                        }),
                    );
                },
            );
            let ledger = Arc::clone(&state.usage);
            let app = build_router(state);
            let key = dlp_key(&app, TEST_COMPLETION_ADMIN, None).await;
            let mut request = user_prompt("hello");
            request["stream"] = json!(true);
            let (status, headers, body) = send_raw(
                app.clone(),
                "POST",
                metrics::COMPLETIONS_ROUTE,
                Some(&key),
                Some(request),
            )
            .await;
            assert_eq!(response_header(&headers, "x-miser-judge"), Some("degraded"));
            if blocked {
                assert_eq!(status, StatusCode::FORBIDDEN);
                assert_eq!(response_header(&headers, "x-miser-dlp"), Some("blocked"));
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"]["code"], "dlp_blocked_output");
            } else {
                assert_eq!(status, StatusCode::OK);
                assert!(String::from_utf8_lossy(&body).contains("data: [DONE]"));
                let (status, headers, _) = send_raw(
                    app.clone(),
                    "POST",
                    metrics::COMPLETIONS_ROUTE,
                    Some(&key),
                    Some(user_prompt(secret)),
                )
                .await;
                assert_eq!(status, StatusCode::FORBIDDEN);
                assert_eq!(response_header(&headers, "x-miser-judge"), Some("not-run"));
                let (status, headers, _) = send_raw(
                    app,
                    "POST",
                    metrics::COMPLETIONS_ROUTE,
                    None,
                    Some(user_prompt("hello")),
                )
                .await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                assert_eq!(response_header(&headers, "x-miser-judge"), Some("not-run"));
            }
            assert_eq!(upstream.requests().await.len(), 1);
            let usage = ledger.summarize(None, None, None);
            assert_eq!(usage.judge_calls, 1);
            assert_eq!(usage.by_model["test/jev-classifier"].cost_usd, 0.001);
        }
        assert_eq!(remote.requests().await.len(), 2);
    }

    #[tokio::test]
    async fn disconnect_during_classifier_jev_charges_the_pending_estimate() {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let remote =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn({
            let arrived = Arc::clone(&arrived);
            async move {
                let route = Router::new().route(
                    "/evaluate",
                    post(move |Json(_): Json<Value>| {
                        let arrived = Arc::clone(&arrived);
                        async move {
                            arrived.notify_one();
                            std::future::pending::<StatusCode>().await
                        }
                    }),
                );
                axum::serve(listener, route).await.unwrap();
            }
        });
        let state = test_state_with(TEST_COMPLETION_ADMIN, remote.base_url.clone(), |config| {
            attach_classifier_jev(config, &remote);
            config.classifier.jev.base_url = format!("http://{address}");
            config.classifier.jev.path = None;
            config.classifier.jev.timeout_ms = 10_000;
            config.cache.enabled = false;
        });
        let (id, key) = state
            .auth
            .create_key_full("tenant", "cli", vec![], None, Some(1.0), None)
            .unwrap();
        let quotas = Arc::clone(&state.quotas);
        let app = build_router(state);
        {
            let call = send_raw(
                app.clone(),
                "POST",
                metrics::COMPLETIONS_ROUTE,
                Some(&key),
                Some(user_prompt("hello")),
            );
            tokio::pin!(call);
            tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(2), arrived.notified()) => result.expect("classifier evaluation reached the provider"),
                _ = &mut call => panic!("completion returned before disconnect"),
            }
        }
        server.abort();
        let (status, summary) = send(
            app.clone(),
            "GET",
            "/admin/usage/summary",
            Some(TEST_COMPLETION_ADMIN),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(summary["requests"], 0);
        assert_eq!(summary["by_key"][id.as_str()]["judge_calls"], 1);
        let usage = &summary["by_model"]["test/jev-classifier"];
        let cost = usage["cost_usd"].as_f64().unwrap();
        assert!(usage["prompt_tokens"].as_u64().unwrap() > 2_000);
        assert!(cost > 0.0);
        assert!(!quotas.check_budget(&id, cost / 2.0));
        assert!(remote.requests().await.is_empty());
        let (_, _, metrics) = send_text(app, "GET", "/metrics", TEST_COMPLETION_ADMIN).await;
        assert!(
            metrics.contains(
                "miser_judge_calls_total{kind=\"classification\",outcome=\"cancelled\"} 1"
            )
        );
    }

    #[tokio::test]
    async fn cancelling_a_dispatched_judge_keeps_its_reservation_and_records_it() {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let server = Router::new().route(
            "/evaluate",
            post({
                let arrived = Arc::clone(&arrived);
                move |Json(_): Json<Value>| {
                    let arrived = Arc::clone(&arrived);
                    async move {
                        arrived.notify_one();
                        std::future::pending::<StatusCode>().await
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let mut state = test_state(TEST_COMPLETION_ADMIN);
        state.config.price_per_1k_usd = Some(0.001);
        let endpoint = miser_types::ClassifierEndpointConfig {
            enabled: true,
            model: "test/judge".into(),
            base_url: format!("http://{address}"),
            api_key: None,
            path: None,
            timeout_ms: 10_000,
            extra: Default::default(),
        };
        state.quality_judge = Some(judge::QualityJudge::new(
            &endpoint,
            "fixture-judge-key".into(),
        ));
        let (_, raw) = state
            .auth
            .create_key_full("tenant", "cli", vec![], None, Some(1.0), None)
            .unwrap();
        let key = state.auth.validate(&raw).unwrap();
        let judge_status = judge_runtime::ResponseStatus::default();
        let mut judge = judge_runtime::RequestJudge::new(
            &state,
            &key,
            "auto",
            "judge-cancellation",
            &judge_status,
        );
        {
            let call = judge.evaluate("quality", |judge| judge.score_query("question", "answer"));
            tokio::pin!(call);
            tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(2), arrived.notified()) => result.expect("judge received the request"),
                _ = &mut call => panic!("judge returned before cancellation"),
            }
        }
        server.abort();
        let summary = state.usage.summarize(None, Some(&key.id), None);
        assert_eq!((summary.requests, summary.judge_calls), (0, 1));
        assert!(summary.cost_usd > 0.0);
        assert!(!state.quotas.check_budget(&key.id, summary.cost_usd / 2.0));
        assert!(
            state
                .metrics
                .render()
                .unwrap()
                .contains("miser_judge_calls_total{kind=\"quality\",outcome=\"cancelled\"} 1")
        );
    }

    /// A pre-flight tier floor is not a quality escalation.
    ///
    /// `effective_tier` raises the tier for tools, low confidence,
    /// `response_format`, an agentic task, or tool history -- none of which
    /// involve the quality gate. Those requests used to increment
    /// `miser_quality_escalations_total`, so the counter meant "tier was
    /// raised" rather than "the Jev judge rejected a response", and
    /// double-counted the requests that genuinely were escalated. Agentic
    /// traffic floors to Hard by construction, so the metric was dominated by
    /// requests no judge ever saw.
    #[tokio::test]
    async fn tier_floor_does_not_count_as_a_quality_escalation() {
        let upstream = spawn_mock_upstream(
            Duration::from_millis(0),
            StatusCode::OK,
            "application/json",
            None,
        )
        .await;
        let mut state = test_state_with_upstream(TEST_COMPLETION_ADMIN, upstream.base_url.clone());
        // Keep the quality gate off so nothing can escalate for real: this
        // test is only about the floor path.
        state.config.quality.enabled = false;
        let app = build_router(state);

        // A trivial-sounding prompt that nevertheless carries a tool, so
        // policy floors the tier above the classifier's.
        let payload = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "noop"}}]
        });
        let (status, _, body) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

        let (status, _, metrics) =
            send_raw(app, "GET", "/metrics", Some(TEST_COMPLETION_ADMIN), None).await;
        assert_eq!(status, StatusCode::OK);
        let metrics = String::from_utf8_lossy(&metrics);
        assert!(
            metrics.contains("miser_tier_floors_total 1"),
            "the tool floor should be recorded as a floor:\n{metrics}"
        );
        assert!(
            metrics.contains("miser_quality_escalations_total 0"),
            "a tier floor must not be reported as a quality escalation:\n{metrics}"
        );
    }

    /// A quality-gate escalation issues a *second* real upstream call, and
    /// both calls cost money. Neither was accounted for correctly:
    ///
    /// - The budget enforcer was charged once, before the gate ran, so the
    ///   escalated call -- the expensive one, at a higher tier -- was free.
    ///   The cap under-counted exactly when the gate was doing its job.
    /// - The usage ledger parsed `usage` from the *final* payload only, so
    ///   the discarded first call's tokens and cost vanished from per-key and
    ///   per-client spend rollups.
    ///
    /// Both calls are now charged, and the ledger sums their real usage
    /// while still writing one record per client request (so request counts
    /// stay correct).
    #[tokio::test]
    async fn escalated_request_charges_and_records_both_upstream_calls() {
        let mock = json!({
            "choices": [{"message":{"content":"mock reply"}}],
            "usage":{"prompt_tokens":3,"completion_tokens":5,"cost":0.000025}
        });
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "application/json",
            Some(mock.to_string()),
        )
        .await;
        let mut state = test_state_with_upstream("", upstream.base_url.clone());
        state.config.price_per_1k_usd = Some(0.001);
        // Force the gate to reject and escalate. No judge is configured, so
        // `deterministic_quality` decides: the mock's "mock reply" scores
        // 0.65, which is below this threshold.
        state.config.quality.enabled = true;
        state.config.quality.minimum_score = 0.99;
        state.config.quality.escalate_on_failure = true;

        let (key_id, raw) = state
            .auth
            .create_key_full("escalating", "-", vec![], None, None, None)
            .unwrap();
        let quotas = Arc::clone(&state.quotas);
        let usage = Arc::clone(&state.usage);
        let app = build_router(state);

        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});
        let (status, headers, body) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            headers
                .get("x-miser-escalated")
                .and_then(|v| v.to_str().ok()),
            Some("true"),
            "the gate should have escalated this request"
        );
        assert_eq!(
            upstream.requests().await.len(),
            2,
            "an escalation must issue a second upstream call"
        );

        // The mock reports 3 prompt / 5 completion tokens per call, so both
        // calls together are 6 / 10. Recording only the escalated payload
        // would report half of that.
        let summary = usage.summarize(None, Some(&key_id), None);
        assert_eq!(
            summary.requests, 1,
            "one client request is one ledger record, even when it cost two calls"
        );
        assert_eq!(
            summary.prompt_tokens, 6,
            "the discarded first call's prompt tokens must still be billed"
        );
        assert_eq!(
            summary.completion_tokens, 10,
            "the discarded first call's completion tokens must still be billed"
        );

        assert_eq!(summary.cost_usd, 0.00005);
        assert!(quotas.check_budget(&key_id, 0.00006));
        assert!(
            !quotas.check_budget(&key_id, 0.000047),
            "both calls must settle at the provider-reported cost"
        );
    }

    #[tokio::test]
    async fn only_reviewed_client_fields_reach_the_tier_route() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with_upstream(TEST_COMPLETION_ADMIN, upstream.base_url.clone());
        let app = build_router(state);
        let body = json!({
            "model": "client-model", "max_tokens": 10, "n": 1,
            "messages": [{"role": "user", "content": "@route:trivial\nhello"}],
            "provider": {"only": ["other"]}, "models": ["other/model"],
            "route": "fallback", "modalities": ["audio"], "service_tier": "priority",
            "plugins": [{"id": "web"}], "reasoning": {"effort": "high"},
            "frequency_penalty": 0.1
        });
        for (field, value) in [
            ("n", json!(20)),
            ("n", json!(0)),
            ("n", json!("1")),
            ("max_completion_tokens", json!(20)),
            ("max_tokens", json!(0)),
        ] {
            let mut invalid = body.clone();
            invalid[field] = value;
            let (status, _) = send(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(TEST_COMPLETION_ADMIN),
                Some(invalid),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
        }
        let (status, reply) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let requests = upstream.requests().await;
        assert_eq!(requests.len(), 1);
        let forwarded = &requests[0];
        assert_eq!(forwarded["model"], "test/trivial");
        for field in [
            "provider",
            "models",
            "route",
            "modalities",
            "service_tier",
            "plugins",
            "reasoning",
        ] {
            assert!(forwarded.get(field).is_none(), "{field}");
        }
        assert_eq!(forwarded["frequency_penalty"], 0.1);
    }

    #[tokio::test]
    async fn budget_reserves_prompt_and_all_opted_in_completions() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("", upstream.base_url.clone(), |config| {
            config.provider.allowed_client_extensions =
                vec![miser_types::ClientRequestExtension::N];
            config.price_per_1k_usd = Some(0.001);
        });
        let key = state
            .auth
            .create_key_with_quotas("budget", "-", vec![], None, Some(0.00040), None)
            .unwrap();
        let app = build_router(state);
        let mut body = json!({
            "model": "auto", "max_completion_tokens": 60, "n": 2,
            "messages": [{"role":"user", "content":"hello ".repeat(40)}]
        });
        let (status, reply) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{reply}");
        assert!(upstream.requests().await.is_empty());
        body["max_completion_tokens"] = json!(25);
        let (status, reply) =
            send(app, "POST", "/v1/chat/completions", Some(&key), Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let requests = upstream.requests().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["n"], 2);
        assert_eq!(requests[0]["max_completion_tokens"], 25);
    }

    #[tokio::test]
    async fn pdf_parser_opt_in_does_not_allow_other_plugins_or_unpriced_media() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
            config.provider.allowed_client_extensions =
                vec![miser_types::ClientRequestExtension::Plugins];
        });
        let capped = state
            .auth
            .create_key_with_quotas("budget", "-", vec![], None, Some(1.0), None)
            .unwrap();
        let app = build_router(state);
        let base = json!({"model":"auto","messages":[{"role":"user","content":"hello"}]});
        let mut pdf = base.clone();
        pdf["messages"][0]["content"] = json!([{"type":"file","file":{"filename":"fixture.pdf","file_data":"data:application/pdf;base64,JVBERg=="}}]);
        let mut image = base.clone();
        image["messages"][0]["content"] = json!([{"type":"image_url","image_url":{"url":"https://example.invalid/image.png","detail":"high"}}]);
        let mut other_plugin = base;
        other_plugin["plugins"] = json!([{"id":"web"}]);
        for (key, body) in [
            (&capped[..], pdf.clone()),
            (&capped[..], image),
            (TEST_COMPLETION_ADMIN, other_plugin),
        ] {
            let (status, _) = send(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(key),
                Some(body),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let plugin = json!([{"id":"file-parser","pdf":{"engine":"mistral-ocr"}}]);
        pdf["plugins"] = plugin.clone();
        let (status, reply) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(pdf),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let requests = upstream.requests().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["plugins"], plugin);
    }

    #[tokio::test]
    async fn prompt_cost_limits_parallel_stream_admission_until_settlement() {
        const ATTEMPTS: usize = 8;
        let cap = 0.00074;
        let payload = |content: String| {
            json!({
                "model":"auto", "stream":true, "max_tokens":1,
                "messages":[{"role":"user", "content":content}],
            })
        };
        // Cost from the provider, not derived from the gateway estimator.
        for (kind, prompt, prompt_tokens) in [
            ("CJK", "界".repeat(96), 110),
            ("code", "i+=1;\n".repeat(80), 325),
        ] {
            let usage =
                json!({"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":1},"choices":[]});
            let upstream = spawn_mock_upstream(
                Duration::ZERO,
                StatusCode::OK,
                "text/event-stream",
                Some(format!("data: {usage}\n\ndata: [DONE]\n\n")),
            )
            .await;
            let state = test_state_with("", upstream.base_url.clone(), |config| {
                config.price_per_1k_usd = Some(0.001);
                config.max_streams_per_key = ATTEMPTS;
            });
            let key = state
                .auth
                .create_key_with_quotas("parallel", "-", vec![], None, Some(cap), None)
                .unwrap();
            let ledger = Arc::clone(&state.usage);
            let app = build_router(state);
            let (status, _) = send(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(&key),
                Some(payload("hello ".repeat(1024))),
            )
            .await;
            assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
            assert!(upstream.requests().await.is_empty());

            let authorization = format!("Bearer {key}");
            let body = payload(prompt).to_string();
            let responses = futures_util::future::join_all((0..ATTEMPTS).map(|_| {
                app.clone().oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/v1/chat/completions")
                        .header("Authorization", authorization.as_str())
                        .header("Content-Type", "application/json")
                        .body(Body::from(body.clone()))
                        .unwrap(),
                )
            }))
            .await;
            // Leave admitted bodies open until all admission decisions are made.
            let mut admitted = 0;
            for response in responses {
                let response = response.unwrap();
                match response.status() {
                    StatusCode::OK => admitted += 1,
                    StatusCode::PAYMENT_REQUIRED => (),
                    status => panic!("{kind}: unexpected completion status: {status}"),
                }
                response.into_body().collect().await.unwrap();
            }
            assert!(admitted > 0, "{kind}: budget should admit affordable work");
            assert_eq!(upstream.requests().await.len(), admitted);
            let usage = ledger.summarize(None, None, None);
            assert_eq!(usage.prompt_tokens, prompt_tokens * admitted as u64);
            assert_eq!(usage.completion_tokens, admitted as u64);
            assert!(
                usage.cost_usd <= cap,
                "{kind}: settled spend exceeded the cap"
            );
        }
    }

    #[tokio::test]
    async fn provider_cost_settles_budgets_and_ledger_on_json_and_sse() {
        let cap = 0.00020;
        let provider_cost = 0.00018;
        for (stream, mime) in [(false, "application/json"), (true, "text/event-stream")] {
            let reported = json!({"usage":{"prompt_tokens":20,"completion_tokens":2,"cost":provider_cost},
                "choices":[{"message":{"content":"hello"}}]});
            let wire_body = if stream {
                format!("data: {reported}\n\ndata: [DONE]\n\n")
            } else {
                reported.to_string()
            };
            let upstream =
                spawn_mock_upstream(Duration::ZERO, StatusCode::OK, mime, Some(wire_body)).await;
            let state = test_state_with("", upstream.base_url.clone(), |config| {
                config.cache.enabled = false;
                config.price_per_1k_usd = Some(0.1);
                config.model_prices.insert(
                    "test/trivial".into(),
                    miser_types::ModelPrice {
                        input_usd_per_million: 1.0,
                        output_usd_per_million: 10.0,
                    },
                );
            });
            let key = state
                .auth
                .create_key_with_quotas("metered", "-", vec![], None, Some(cap), None)
                .unwrap();
            let ledger = Arc::clone(&state.usage);
            let app = build_router(state);
            let mut payload = user_prompt("hi");
            payload["stream"] = json!(stream);
            payload["max_tokens"] = json!(4);
            for expected in [StatusCode::OK, StatusCode::PAYMENT_REQUIRED] {
                let (status, body) = send(
                    app.clone(),
                    "POST",
                    "/v1/chat/completions",
                    Some(&key),
                    Some(payload.clone()),
                )
                .await;
                assert_eq!(status, expected, "{body}");
            }
            assert_eq!(upstream.requests().await.len(), 1);
            let usage = ledger.summarize(None, None, None);
            assert_eq!((usage.prompt_tokens, usage.completion_tokens), (20, 2));
            assert_eq!(usage.cost_usd, provider_cost);
        }
    }

    #[test]
    fn usage_without_valid_provider_cost_uses_directional_rates_and_honors_reported_zero() {
        let mut state = test_state("");
        state.config.model_prices.insert(
            "test/trivial".into(),
            miser_types::ModelPrice {
                input_usd_per_million: 2.0,
                output_usd_per_million: 9.0,
            },
        );
        let estimate = accounting::Estimate::for_model(&state.config, "test/trivial", (100, 20));
        for (input, expected) in [
            (
                r#"{"usage":{"prompt_tokens":30,"completion_tokens":5}}"#,
                0.000_105,
            ),
            (r#"{"usage":{"completion_tokens":5,"cost":-1}}"#, 0.000_245),
            (r#"{"usage":{"cost":0.0}}"#, 0.0),
        ] {
            let usage = estimate.read_json(input.as_bytes());
            assert!((usage.cost_usd - expected).abs() < 1e-12, "{input}");
        }
    }

    #[test]
    fn partial_provider_usage_keeps_only_the_missing_side_estimated() {
        let state = test_state("");
        let estimate = accounting::Estimate::for_model(&state.config, "test/trivial", (80, 32));
        for (report, expected) in [
            (r#"{"usage":{"completion_tokens":7}}"#, (80, 7)),
            (
                r#"{"usage":{"prompt_tokens":49,"completion_tokens":null}}"#,
                (49, 32),
            ),
            (
                r#"{"usage":{"prompt_tokens":6,"completion_tokens":0}}"#,
                (6, 0),
            ),
        ] {
            assert_eq!(estimate.read_json(report.as_bytes()).tokens, expected);
            let sse = format!("data: {report}\r\n\r\ndata: [DONE]\r\n\r\n");
            assert_eq!(
                estimate
                    .read_response("text/event-stream", sse.as_bytes())
                    .tokens,
                expected
            );
        }
    }

    /// Streaming must not be a way to spend for free.
    ///
    /// Budget enforcement lived entirely inside the non-streaming branch, so a
    /// client that set `stream: true` was recorded in the usage ledger but
    /// never charged. A key with a `monthly_budget_usd` cap could therefore
    /// issue unlimited streaming requests and never exhaust it. The comment on
    /// the streaming `record_usage` call even claimed it recorded "the same
    /// monotonic estimate the budget enforcer uses", which was not true.
    #[tokio::test]
    async fn streaming_requests_are_charged_to_the_monthly_budget() {
        let sse = concat!(
            "data: {\"id\":\"mock-chunk\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some(sse.into()),
        )
        .await;
        let mut state = test_state_with_upstream("", upstream.base_url.clone());
        state.config.price_per_1k_usd = Some(0.001);
        let raw = state
            .auth
            .create_key_with_quotas("streaming", "-", vec![], None, Some(0.00017), None)
            .unwrap();
        let app = build_router(state);
        let payload = json!({"model":"auto","stream":true,"max_tokens":70,"messages":[{"role":"user","content":"hi"}]});

        let (first, body) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(first, StatusCode::OK, "{body}");

        let (second, body) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload),
        )
        .await;
        assert_eq!(
            second,
            StatusCode::PAYMENT_REQUIRED,
            "a streaming request must be charged, so the cap is exhausted: {body}"
        );
        assert_eq!(
            upstream.requests().await.len(),
            1,
            "the budget-exhausted request must be rejected before the upstream"
        );
    }

    #[tokio::test]
    async fn the_gateway_requests_and_records_streamed_usage_without_client_opt_in() {
        let sse = concat!(
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"}}]}\n\n",
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":1200,\"completion_tokens\":37,\"total_tokens\":1237}}\n\n",
            "data: [DONE]\n\n",
        );
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some(sse.into()),
        )
        .await;
        let mut state = test_state_with_upstream("", upstream.base_url.clone());
        state.config.price_per_1k_usd = Some(0.001);
        let raw = state
            .auth
            .create_key_with_quotas("stream-usage", "-", vec![], None, Some(10.0), None)
            .unwrap();
        let app = build_router(state.clone());
        let payload = json!({
            "model": "auto",
            "stream": true,
            "max_tokens": 110,
            "messages": [{"role": "user", "content": "hi"}]
        });

        let (status, body) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        assert_eq!(
            upstream.requests().await[0]["stream_options"]["include_usage"],
            true
        );
        let summary = state.usage.summarize(None, None, None);
        assert_eq!(summary.requests, 1, "exactly one record per client request");
        assert_eq!(
            summary.prompt_tokens, 1200,
            "prompt tokens must come from the provider, not be 0"
        );
        assert_eq!(
            summary.completion_tokens, 37,
            "completion tokens must be the real count, not the estimate"
        );
    }

    /// The budget is reserved on the estimate so a cap holds before the answer
    /// exists, then reconciled to the real cost. Without reconciliation a
    /// streaming tenant burns its cap ~100x faster than it actually spends, and
    /// a correct ledger still 402s them.
    #[tokio::test]
    async fn a_streaming_reservation_is_reconciled_to_the_real_cost() {
        let sse = concat!(
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"}}]}\n\n",
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":5,\"total_tokens\":105}}\n\n",
            "data: [DONE]\n\n",
        );
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some(sse.into()),
        )
        .await;
        let mut state = test_state_with_upstream("", upstream.base_url.clone());
        // 105 real tokens cost $0.000105. Each reservation is slightly higher
        // than the actual charge, so five requests fit only after reconciliation.
        state.config.price_per_1k_usd = Some(0.001);
        let raw = state
            .auth
            .create_key_with_quotas("reconcile", "-", vec![], None, Some(0.00064), None)
            .unwrap();
        let app = build_router(state.clone());
        let payload = json!({
            "model": "auto",
            "stream": true,
            "max_tokens": 110,
            "messages": [{"role": "user", "content": "hi"}]
        });

        for attempt in 1..=5 {
            let (status, body) = send(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(&raw),
                Some(payload.clone()),
            )
            .await;
            // The fifth reservation fits only if the first four estimates
            // were reconciled to the real charges.
            assert_eq!(
                status,
                StatusCode::OK,
                "call {attempt} should fit in the cap once reconciled: {body}"
            );
        }

        // The sixth reservation cannot fit in the remaining budget.
        let (status, body) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::PAYMENT_REQUIRED,
            "the cap must still bind on the real spend: {body}"
        );
    }

    /// Missing usage must leave the estimate of the tokens actually allowed
    /// upstream in place, not the larger client-supplied output cap.
    #[tokio::test]
    async fn a_stream_without_a_usage_frame_falls_back_to_the_estimate() {
        let sse = concat!(
            "data: {\"id\":\"mock-chunk\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some(sse.into()),
        )
        .await;
        let state = test_state_with("", upstream.base_url.clone(), |config| {
            config.price_per_1k_usd = Some(0.001);
            for route in config.tiers.values_mut() {
                route.max_tokens = Some(256);
            }
        });
        let raw = state
            .auth
            .create_key_with_quotas("no-usage", "-", vec![], None, Some(10.0), None)
            .unwrap();
        let app = build_router(state.clone());

        let (status, body) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(json!({"model":"auto","stream":true,"max_tokens":2048,"messages":[{"role":"user","content":"hi"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        assert_eq!(upstream.requests().await[0]["max_tokens"], 256);
        let summary = state.usage.summarize(None, None, None);
        assert_eq!(summary.requests, 1);
        assert!(
            summary.prompt_tokens > 0,
            "missing usage must not erase input spend"
        );
        assert_eq!(
            summary.completion_tokens, 256,
            "with no usage frame the actual output cap must stand in"
        );
    }

    /// A session must not leak across API keys.
    ///
    /// The session tracker keeps the *highest* tier a conversation has seen and
    /// never lowers it, and its key was derived only from client-supplied data
    /// (`user`, else a hash of the first user message) with no tenant scoping.
    /// So two different API keys whose clients send the same `user` -- a
    /// routine thing for OpenAI-compatible clients to hardcode -- shared one
    /// session, and a cheap request on key B was served by the expensive tier
    /// key A had already pulled the session up to. That is both a cross-tenant
    /// cost leak and a way to hit a `403` for a tier key B is not allowed.
    #[tokio::test]
    async fn session_tier_does_not_leak_across_api_keys() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let mut state = test_state_with_upstream("", upstream.base_url.clone());
        state.config.session.enabled = true;
        let (_a_id, key_a) = state
            .auth
            .create_key_full("tenant-a", "-", vec![], None, None, None)
            .unwrap();
        let (_b_id, key_b) = state
            .auth
            .create_key_full("tenant-b", "-", vec![], None, None, None)
            .unwrap();
        let app = build_router(state);

        // Tenant A runs an expensive conversation under a shared `user` id.
        let expensive = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "@route:hard\ndesign a system"}],
            "user": "shared-client-id"
        });
        let (status, headers, body) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key_a),
            Some(expensive),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            headers.get("x-miser-tier").and_then(|v| v.to_str().ok()),
            Some("hard"),
            "tenant A should have been routed to the hard tier"
        );

        // Tenant B sends a trivial request under the *same* `user` id.
        let trivial = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "hi"}],
            "user": "shared-client-id"
        });
        let (status, headers, body) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key_b),
            Some(trivial),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            headers.get("x-miser-tier").and_then(|v| v.to_str().ok()),
            Some("trivial"),
            "tenant B must not inherit tenant A's session tier"
        );
    }

    /// An escalated response must ship the escalated call's own status and
    /// headers, not the discarded attempt's.
    ///
    /// The gateway snapshots `settled_status` / `settled_headers` before the
    /// quality gate runs and then swaps in the retry's body, but never refreshes
    /// the snapshot. So a client asking for a retry got the retry's bytes
    /// labelled with the first call's `x-request-id` and timing headers, and
    /// both cache layers stored that mismatched pair to replay later. Not
    /// protocol-breaking -- `content-length` is not on the pass-through
    /// allow-list, so axum recomputes it -- but the response stops describing
    /// itself, and the mislabelled pair is persisted.
    #[tokio::test]
    async fn escalation_applies_each_tiers_output_cap_and_preserves_client_sampling() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let app = build_router(test_state_with(
            TEST_COMPLETION_ADMIN,
            upstream.base_url.clone(),
            |config| {
                for (tier, tokens, temperature) in [
                    (ComplexityTier::Trivial, 16, 0.1),
                    (ComplexityTier::Simple, 64, 0.5),
                ] {
                    let route = config.tiers.get_mut(&tier).unwrap();
                    route.max_tokens = Some(tokens);
                    route.temperature = Some(temperature);
                }
                config.quality.enabled = true;
                config.quality.minimum_score = 0.99;
                config.quality.escalate_on_failure = true;
            },
        ));
        for overrides in [false, true] {
            let mut payload = user_prompt("hi");
            if overrides {
                payload["max_completion_tokens"] = json!(32);
                payload["temperature"] = json!(0.25);
            }
            let (status, _, _) = send_raw(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(TEST_COMPLETION_ADMIN),
                Some(payload),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        let requests = upstream.requests().await;
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0]["max_tokens"], 16);
        assert_eq!(requests[1]["max_tokens"], 64);
        assert_eq!(requests[1]["temperature"], 0.5);
        for (request, cap) in requests[2..].iter().zip([16, 32]) {
            assert!(request.get("max_tokens").is_none());
            assert_eq!(request["max_completion_tokens"], cap);
            assert_eq!(request["temperature"], 0.25);
        }
    }

    #[tokio::test]
    async fn escalated_response_ships_the_escalated_calls_headers() {
        let upstream =
            spawn_mock_upstream_tagged(Duration::ZERO, StatusCode::OK, "application/json", None)
                .await;
        let mut state = test_state_with_upstream(TEST_COMPLETION_ADMIN, upstream.base_url.clone());
        state.config.quality.enabled = true;
        state.config.quality.minimum_score = 0.99;
        state.config.quality.escalate_on_failure = true;
        let app = build_router(state);

        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});
        let (status, headers, body) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            headers
                .get("x-miser-escalated")
                .and_then(|v| v.to_str().ok()),
            Some("true"),
            "the gate should have escalated this request"
        );
        assert_eq!(upstream.requests().await.len(), 2, "expected a retry");
        assert_eq!(
            headers.get("x-request-id").and_then(|v| v.to_str().ok()),
            Some("mock-call-1"),
            "the body came from the second call, so its headers must too"
        );
    }

    #[tokio::test]
    async fn dlp_reports_the_verdict_of_the_served_quality_attempt() {
        for (initial, retry, content, escalated) in [
            ("original reply", "block-marker", "original reply", "false"),
            ("original reply", "malformed", "original reply", "false"),
            ("original reply", "", "original reply", "false"),
            ("redact-marker", "retry reply", "retry reply", "true"),
        ] {
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let upstream_calls = Arc::clone(&calls);
            let upstream = Router::new().route(
                "/chat/completions",
                post(move |Json(request): Json<Value>| {
                    upstream_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    async move {
                        let content = if request["model"] == "test/trivial" {
                            initial
                        } else {
                            retry
                        };
                        if content == "malformed" {
                            return ([("content-type", "application/json")], "invalid JSON")
                                .into_response();
                        }
                        Json(json!({"choices":[{"message":{"content":content}}]})).into_response()
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let server =
                tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
            let mut state = test_state_with(TEST_COMPLETION_ADMIN, base_url, |config| {
                config.dlp = dlp_config(
                    "enforce",
                    "output",
                    json!({"output": {
                        "direction": "output", "rules": {
                            "private_fixture":{"action":"block","pattern":"block-marker"},
                            "redact_fixture":{"action":"redact","pattern":"redact-marker"}
                        }
                    }}),
                );
            });
            state.config.quality.enabled = true;
            state.config.quality.minimum_score = 0.99;
            state.config.quality.escalate_on_failure = true;
            let (status, headers, bytes) = send_raw(
                build_router(state),
                "POST",
                "/v1/chat/completions",
                Some(TEST_COMPLETION_ADMIN),
                Some(user_prompt("hi")),
            )
            .await;
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                response_header(&headers, "x-miser-escalated"),
                Some(escalated)
            );
            assert_eq!(response_header(&headers, "x-miser-dlp"), Some("clean"));
            assert_eq!(body["choices"][0]["message"]["content"], content);
            assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
            server.abort();
        }
    }

    #[tokio::test]
    async fn quality_escalation_compares_the_actual_upstream_models() {
        use miser_types::{CatalogSnapshot, RoutingMode, TierPin};

        for (configured_next, catalog_next, expected_models) in [
            ("test/trivial", None, &["test/trivial"][..]),
            ("test/simple", Some("catalog/first"), &["catalog/first"][..]),
            (
                "test/trivial",
                Some("catalog/next"),
                &["catalog/first", "catalog/next"][..],
            ),
        ] {
            let upstream =
                spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
            let snapshot_path = unique_temp_path("miser_retry_pins", "json");
            if let Some(next) = catalog_next {
                let snapshot = CatalogSnapshot {
                    pins: [
                        (ComplexityTier::Trivial, "catalog/first"),
                        (ComplexityTier::Simple, next),
                    ]
                    .into_iter()
                    .map(|(tier, model)| {
                        (
                            tier,
                            TierPin {
                                model: model.into(),
                                candidates: vec![model.into()],
                            },
                        )
                    })
                    .collect(),
                    ..CatalogSnapshot::default()
                };
                std::fs::write(&snapshot_path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
            }
            let mut state =
                test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
                    config.tiers.get_mut(&ComplexityTier::Simple).unwrap().model =
                        configured_next.into();
                    config.routing.mode = if catalog_next.is_some() {
                        RoutingMode::Catalog
                    } else {
                        RoutingMode::Fixed
                    };
                    config.routing.cache_path = Some(snapshot_path.display().to_string());
                });
            if catalog_next.is_some() {
                std::fs::remove_file(snapshot_path).unwrap();
            }
            state.config.quality.enabled = true;
            state.config.quality.minimum_score = 0.99;
            state.config.quality.escalate_on_failure = true;
            let (status, headers, _) = send_raw(
                build_router(state),
                "POST",
                "/v1/chat/completions",
                Some(TEST_COMPLETION_ADMIN),
                Some(json!({"model":"auto","messages":[{"role":"user","content":"hi"}]})),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let requests = upstream.requests().await;
            let models: Vec<_> = requests
                .iter()
                .map(|request| request["model"].as_str().unwrap())
                .collect();
            assert_eq!(models, expected_models);
            assert_eq!(headers["x-miser-model"], *expected_models.last().unwrap());
        }
    }

    /// A malformed `PATCH` must be rejected, never silently interpreted as
    /// "remove this restriction".
    ///
    /// The handler built `Option<Option<T>>` with `body.get(..).map(Value::as_*)`,
    /// so a value of the wrong JSON type produced `Some(None)`, and
    /// `update_key` assigns that inner `None` -- clearing the field --
    /// while the handler answers `200 {"updated": true}`. So
    /// `{"monthly_budget_usd": "10.00"}` (a stringified number, which is what a
    /// shell-quoted curl or a client that stringifies numerics sends) silently
    /// deleted the spend cap, and `{"rate_limit_rpm": "60"}` deleted the rate
    /// limit. `{"allowed_tiers": "hard"}` became an empty allowlist, which
    /// `completions_inner` reads as "all tiers allowed". Every one of these
    /// removed a cost or safety control and reported success.
    #[tokio::test]
    async fn update_key_rejects_wrongly_typed_restrictions() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with_upstream("secret-admin", upstream.base_url.clone());
        let (id, _) = state
            .auth
            .create_key_full("typed", "-", vec![], Some(60), Some(10.0), None)
            .unwrap();
        let app = build_router(state);

        for (field, bad_value) in [
            ("monthly_budget_usd", json!("10.00")),
            ("rate_limit_rpm", json!("60")),
            ("allowed_tiers", json!("hard")),
        ] {
            let (status, _, body) = send_raw(
                app.clone(),
                "PATCH",
                &format!("/admin/keys/{id}"),
                Some("secret-admin"),
                Some(json!({ field: bad_value })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{field} = {bad_value} must be rejected, got: {}",
                String::from_utf8_lossy(&body)
            );
        }

        // Nothing was silently dropped along the way.
        let (status, _, body) = send_raw(
            app,
            "GET",
            &format!("/admin/keys/{id}"),
            Some("secret-admin"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let key: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            key["monthly_budget_usd"],
            json!(10.0),
            "the spend cap must survive a rejected PATCH"
        );
        assert_eq!(
            key["rate_limit_rpm"],
            json!(60),
            "the rate limit must survive a rejected PATCH"
        );
    }

    /// An out-of-range `rate_limit_rpm` must be rejected too, not truncated.
    /// `4294967396 as u32` is `100`, so a typo silently produced a 100 rpm cap.
    #[tokio::test]
    async fn update_key_rejects_out_of_range_rate_limit() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with_upstream("secret-admin", upstream.base_url.clone());
        let (id, _) = state
            .auth
            .create_key_full("range", "-", vec![], None, None, None)
            .unwrap();
        let app = build_router(state);

        let (status, _, body) = send_raw(
            app,
            "PATCH",
            &format!("/admin/keys/{id}"),
            Some("secret-admin"),
            Some(json!({"rate_limit_rpm": 4_294_967_396u64})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "an rpm above u32::MAX must be rejected, not truncated: {}",
            String::from_utf8_lossy(&body)
        );
    }

    /// A wrong-typed quota field on `POST /admin/keys` used to be silently
    /// dropped, because the handler read the body with `Value::as_*` and a
    /// `None` from those means "no restriction". The caller got a `200` and a
    /// working key that had no rate limit, no budget cap, and every tier
    /// allowed. `update_key` already rejected exactly this class; only
    /// `create_key` was left guessing in the operator's favour. `4294967296`
    /// is the same bug in the other direction: `as u32` truncated it to `0`,
    /// so the key rejected every request forever.
    #[tokio::test]
    async fn create_key_rejects_unusable_quota_fields_instead_of_dropping_them() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with_upstream("secret-admin", upstream.base_url.clone());
        let app = build_router(state);

        for body in [
            // What a shell-quoted curl, or any client that stringifies
            // numerics, actually sends.
            json!({"owner": "x", "rate_limit_rpm": "60"}),
            json!({"owner": "x", "monthly_budget_usd": "10.00"}),
            json!({"owner": "x", "allowed_tiers": "hard"}),
            json!({"owner": "x", "expires_at": "1767225600"}),
            json!({"owner": "x", "rate_limit_rpm": -1}),
            json!({"owner": "x", "owner": 7}),
            // Above u32::MAX: truncates to 0 under `as u32`.
            json!({"owner": "x", "rate_limit_rpm": 4_294_967_296u64}),
        ] {
            let (status, _, raw) = send_raw(
                app.clone(),
                "POST",
                "/admin/keys",
                Some("secret-admin"),
                Some(body.clone()),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{body} must be rejected, not silently reinterpreted: {}",
                String::from_utf8_lossy(&raw)
            );
        }
    }

    #[tokio::test]
    async fn budgets_are_never_silently_unpriced_on_keys_or_requests() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with_upstream("secret-admin", upstream.base_url.clone());
        let (id, existing) = state
            .auth
            .create_key_full("legacy", "-", vec![], None, Some(1.0), None)
            .unwrap();
        let app = build_router(state);
        let path = format!("/admin/keys/{id}");
        for (method, route) in [("POST", "/admin/keys"), ("PATCH", path.as_str())] {
            let (status, body) = send(
                app.clone(),
                method,
                route,
                Some("secret-admin"),
                Some(json!({"monthly_budget_usd":2.0})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("requires model_prices or price_per_1k_usd")
            );
        }
        let payload = user_prompt("hi");
        let (status, body) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&existing),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "budget_pricing_unavailable");
        assert!(upstream.requests().await.is_empty());
        let (status, _) = send(
            app.clone(),
            "PATCH",
            &path,
            Some("secret-admin"),
            Some(json!({"monthly_budget_usd":null})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&existing),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    /// The positive control: a well-formed body still creates a key that keeps
    /// every quota it asked for, so the stricter parsing did not start
    /// rejecting legitimate callers.
    #[tokio::test]
    async fn create_key_keeps_well_formed_quota_fields() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("secret-admin", upstream.base_url.clone(), |config| {
            config.price_per_1k_usd = Some(0.001);
        });
        let app = build_router(state.clone());

        let (status, _, raw) = send_raw(
            app.clone(),
            "POST",
            "/admin/keys",
            Some("secret-admin"),
            Some(json!({
                "owner": "acme",
                "client": "cli",
                "allowed_tiers": ["hard", "reasoning"],
                "rate_limit_rpm": 120,
                "monthly_budget_usd": 25.5,
                "expires_at": 1_767_225_600u64,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&raw));
        let id = serde_json::from_slice::<Value>(&raw).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let (status, _, raw) = send_raw(
            app,
            "GET",
            &format!("/admin/keys/{id}"),
            Some("secret-admin"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&raw));
        let stored = serde_json::from_slice::<Value>(&raw).unwrap();
        assert_eq!(stored["allowed_tiers"], json!(["hard", "reasoning"]));
        assert_eq!(stored["rate_limit_rpm"], 120);
        assert_eq!(stored["monthly_budget_usd"], 25.5);
        assert_eq!(stored["expires_at"], 1_767_225_600u64);
        assert_eq!(stored["owner"], "acme");
    }

    /// `PATCH` must be able to revoke a key and set an expiry. Both fields used
    /// to be ignored while the API answered `{"updated": true}`, so the only
    /// way to neutralise a leaked key was `DELETE` -- which discards the
    /// record along with the key's usage history.
    #[tokio::test]
    async fn update_key_can_revoke_and_set_expiry() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with_upstream("secret-admin", upstream.base_url.clone());
        let (id, raw) = state
            .auth
            .create_key_full("owner", "-", vec![], None, None, None)
            .unwrap();
        let app = build_router(state);

        let completions = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});
        let (status, body) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(completions.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Revoke: the key must be refused, and distinctly so.
        let (status, _, body) = send_raw(
            app.clone(),
            "PATCH",
            &format!("/admin/keys/{id}"),
            Some("secret-admin"),
            Some(json!({"active": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let (status, body) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(completions.clone()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a revoked key must be refused: {body}"
        );

        // Expiry, in the past so it is immediately effective.
        let (status, _, body) = send_raw(
            app.clone(),
            "PATCH",
            &format!("/admin/keys/{id}"),
            Some("secret-admin"),
            Some(json!({"expires_at": 1u64})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let (status, body) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(completions),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "an expired key must be refused: {body}"
        );

        // Still revoked: expiry did not quietly restore it.
        let (status, _, body) = send_raw(
            app,
            "GET",
            &format!("/admin/keys/{id}"),
            Some("secret-admin"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let key: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(key["active"], json!(false), "still revoked");
        assert_eq!(key["expires_at"], json!(1), "expiry was recorded");
    }

    /// A failing quality-gate escalation must count against the catalog
    /// failover machinery.
    ///
    /// `report_upstream_outcome` was only ever called for the *first* attempt.
    /// The escalated retry is a real upstream call that can fail on its own --
    /// and it runs against a different, more expensive tier's active model --
    /// yet its outcome was discarded. So the model the gateway escalated *to*
    /// could never accumulate failures and could never fail over, no matter how
    /// many escalating requests it broke. Every one of those requests kept
    /// burning a first attempt plus a failing escalation against a model the
    /// failover logic was supposed to protect.
    #[tokio::test]
    async fn failed_escalation_is_reported_to_the_failover_counter() {
        // First call succeeds, the escalation (second call) fails with 503.
        let upstream = spawn_mock_upstream_failing_after(1, "application/json", None).await;
        let app = build_router(test_state_with(
            "secret-admin",
            upstream.base_url.clone(),
            |config| {
                config.routing.mode = miser_types::RoutingMode::Catalog;
                config.routing.failover_threshold = 1;
                // Without this the router loads the relative, gitignored
                // `catalog/models.json`, i.e. whatever snapshot happens to exist
                // in the working directory. That file is developer-local, so the
                // test would depend on the checkout and could promote real models
                // rather than the config seed.
                config.routing.cache_path = Some(
                    unique_temp_path("miser_test_catalog_seed", "json")
                        .display()
                        .to_string(),
                );
                config.quality.enabled = true;
                config.quality.minimum_score = 0.99;
                config.quality.escalate_on_failure = true;
            },
        ));

        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});
        // An admin key is configured, so the completions path is no longer in
        // open-access mode and the request must authenticate.
        let (status, _, body) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some("secret-admin"),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            upstream.requests().await.len(),
            2,
            "the gate should have escalated, and the retry should have failed"
        );

        let (status, _, body) =
            send_raw(app, "GET", "/admin/catalog", Some("secret-admin"), None).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let catalog: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            catalog["enabled"],
            json!(true),
            "catalog routing must be on"
        );
        let simple = catalog["tiers"]
            .as_array()
            .expect("tiers array")
            .iter()
            .find(|tier| tier["tier"] == json!("simple"))
            .expect("simple tier present")
            .clone();
        assert_eq!(
            simple["consecutive_failures"],
            json!(1),
            "the escalated call's 503 must be counted against the escalated tier: {simple}"
        );
    }

    /// The provider HTTP client must have a timeout.
    ///
    /// `ProviderConfig` was built with only `base_url` and `api_key`, so
    /// `timeout_seconds` stayed `None` and reqwest was constructed with *no*
    /// timeout at all. Every upstream call was then bounded only by the axum
    /// `TimeoutLayer` -- which does not cover every caller: the startup catalog
    /// refresh is a spawned task outside the request stack, so a hung
    /// `/models` response could keep it waiting indefinitely, and an admin
    /// refresh held a concurrency permit until the 300s layer fired.
    #[test]
    fn provider_client_gets_a_timeout() {
        let base: GatewayConfig =
            toml::from_str(include_str!("../../../config/miser.toml")).unwrap();

        let default_config = provider_client_config(&base, "sk-test");
        assert_eq!(
            default_config.timeout_seconds,
            Some(DEFAULT_REQUEST_TIMEOUT_MS.div_ceil(1000)),
            "the provider must fall back to the gateway's request deadline"
        );

        // An explicit ceiling is honoured, and reaches the transport.
        let mut tuned = base.clone();
        tuned
            .extra
            .insert("request_timeout_ms".into(), json!(45_000u64));
        assert_eq!(
            provider_client_config(&tuned, "sk-test").timeout_seconds,
            Some(45)
        );

        // Sub-second deadlines must round *up*, never down: flooring makes the
        // transport give up before the request layer, and flooring all the way
        // to zero makes reqwest fail every request instantly.
        let mut fractional = base.clone();
        fractional
            .extra
            .insert("request_timeout_ms".into(), json!(2_500u64));
        assert_eq!(
            provider_client_config(&fractional, "sk-test").timeout_seconds,
            Some(3),
            "a 2.5s deadline must not become a 2s transport timeout"
        );
        let mut tiny = base.clone();
        tiny.extra
            .insert("request_timeout_ms".into(), json!(500u64));
        assert_eq!(
            provider_client_config(&tiny, "sk-test").timeout_seconds,
            Some(1),
            "a sub-second deadline must not floor to an immediate failure"
        );

        // A nonsense value must not produce a zero timeout, which reqwest
        // treats as "give up immediately".
        let mut broken = base.clone();
        broken
            .extra
            .insert("request_timeout_ms".into(), json!(0u64));
        assert_eq!(
            provider_client_config(&broken, "sk-test").timeout_seconds,
            Some(DEFAULT_REQUEST_TIMEOUT_MS.div_ceil(1000)),
            "a zero/negative ceiling must fall back, not fail every request instantly"
        );
    }

    /// An unrecognised `window` must not silently mean "no lower bound".
    ///
    /// `window_since` mapped every unknown value to `None`, so `window=90d` --
    /// or any typo -- became a full scan of an append-only ledger that is never
    /// rotated. Only an explicit `all` may do that.
    #[test]
    fn unknown_usage_window_falls_back_to_a_bounded_one() {
        // `window_since` reads the clock itself, so bracket rather than snapshot
        // it: a second boundary falling between the two calls would otherwise
        // fail the test.
        let before = unix_now();
        let day = window_since(Some("24h")).expect("24h is bounded");
        let after = unix_now();
        assert!(
            (before.saturating_sub(86_400)..=after.saturating_sub(86_400)).contains(&day),
            "24h should resolve to now-86400 within the bracket, got {day}"
        );
        // Ordering, not exact values: a shorter window has a *later* lower
        // bound, so 24h > 7d > 30d.
        let week = window_since(Some("7d")).expect("7d is bounded");
        let month = window_since(Some("30d")).expect("30d is bounded");
        assert!(day > week, "24h is a later lower bound than 7d");
        assert!(week > month, "7d is a later lower bound than 30d");
        assert_eq!(
            window_since(None),
            window_since(Some("30d")),
            "the default must be the same bounded 30d window"
        );
        assert_eq!(
            window_since(Some("all")),
            None,
            "only an explicit `all` may scan the whole ledger"
        );
        for unknown in ["90d", "forever", "", "30D", "-1"] {
            assert!(
                window_since(Some(unknown)).is_some(),
                "window={unknown:?} must fall back to a bounded window"
            );
        }
    }

    /// Deleting a key must release its quota state.
    ///
    /// `QuotaEnforcer`'s `windows` and `spend` maps only ever grew -- entries
    /// were inserted by `or_insert` and never removed. `delete_key` reaches
    /// `AuthManager`, which has no handle on the enforcer, so every key id that
    /// ever carried a rate limit or ever spent money left a permanent entry
    /// behind for the life of the process. On a long-lived gateway that issues
    /// per-tenant keys the maps grow monotonically, and a recycled id would
    /// inherit a stranger's spend and rate-limit window.
    #[tokio::test]
    async fn deleting_a_key_releases_its_quota_state() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let mut state = test_state_with_upstream("secret-admin", upstream.base_url.clone());
        state.config.price_per_1k_usd = Some(0.001);
        let cap = 0.001;
        let (id, raw) = state
            .auth
            .create_key_full("ephemeral", "-", vec![], None, Some(cap), None)
            .unwrap();
        let quotas = Arc::clone(&state.quotas);
        let app = build_router(state);

        let payload =
            json!({"model":"auto","max_tokens":6,"messages":[{"role":"user","content":"hi"}]});
        let (status, body) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !quotas.check_budget(&id, 0.000007),
            "the request must record spend"
        );

        let window = quotas.reserve_spend(&id, None, cap).unwrap();
        assert!(
            !quotas.check_budget(&id, cap),
            "the reservation must fill the budget before deletion"
        );
        let (status, _, body) = send_raw(
            app,
            "DELETE",
            &format!("/admin/keys/{id}"),
            Some("secret-admin"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        quotas.adjust_spend(&id, cap, window);
        assert!(
            quotas.check_budget(&id, cap),
            "a deleted key must not keep its spend on the books forever"
        );
    }

    /// Traffic authenticated by the shared admin key must still be accounted
    /// for.
    ///
    /// The admin key is deliberately accepted on `/v1/chat/completions` so an
    /// operator can smoke-test without minting a key, but it left
    /// `authenticated_key` as `None`, and `record_usage` returns immediately on
    /// `None`. So every such request was served, billed to the operator's
    /// upstream account, and then vanished: `GET /admin/usage/summary` reported
    /// `requests: 0, cost_usd: 0.0` for all of it. The untracked spend was
    /// invisible in the very dashboard built to detect it.
    ///
    /// The quota and tier gates are unchanged in effect -- the synthetic key
    /// carries no rate limit, no budget and no tier allowlist, so all three are
    /// no-ops, exactly as they were when the key was `None`.
    #[tokio::test]
    async fn admin_key_traffic_is_attributed_in_the_usage_ledger() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let mut state = test_state_with_upstream("secret-admin", upstream.base_url.clone());
        state.config.price_per_1k_usd = Some(0.001);
        let usage = Arc::clone(&state.usage);
        let app = build_router(state);

        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});
        let (status, _, body) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some("secret-admin"),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

        let summary = usage.summarize(None, None, None);
        assert_eq!(
            summary.requests, 1,
            "admin-key traffic must appear in the ledger"
        );
        assert!(
            summary.cost_usd > 0.0,
            "admin-key traffic must contribute to reported cost, got {}",
            summary.cost_usd
        );
        assert_eq!(
            summary.by_key.len(),
            1,
            "it must be attributed somewhere queryable: {:?}",
            summary.by_key
        );
    }

    /// A stream that starts healthy and then dies must count as an upstream
    /// failure.
    ///
    /// Failover was decided from the response *headers* alone, so a model that
    /// reliably answered `200` and then dropped the connection mid-SSE was
    /// recorded as a success every time. It could never accumulate failures and
    /// so never failed over: clients kept receiving truncated streams from a
    /// model the failover logic was supposed to have retired. Long generations
    /// and provider-side read timeouts make exactly this the common streaming
    /// failure, not the rare one.
    ///
    /// The promotion necessarily lands after the headers are already on the
    /// wire, so it protects the *next* request rather than rescuing this one --
    /// which is the best available once bytes have been sent.
    #[tokio::test]
    async fn a_stream_that_dies_midway_is_counted_as_a_failure() {
        // Announce a healthy chunked SSE response, deliver one event, then hang
        // up without the terminating zero-length chunk. Chunked framing is what
        // makes that an error rather than a clean end-of-body: without a
        // `Content-Length`, HTTP treats connection close as a normal end.
        let event =
            "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"}}]}\n\n";
        let truncated_sse = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}",
            event.len(),
            event
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(truncated_sse.as_bytes()).await;
                let _ = sock.flush().await;
                // Close without `0\r\n\r\n`.
            }
        });

        let state = test_state_with("secret-admin", format!("http://{addr}"), |config| {
            config.routing.mode = miser_types::RoutingMode::Catalog;
            config.routing.failover_threshold = 2;
            // Without this the router loads the relative, gitignored
            // `catalog/models.json`, i.e. whatever snapshot happens to exist in
            // the working directory. That file is developer-local, so the test
            // would depend on the checkout and could promote real models rather
            // than the config seed.
            config.routing.cache_path = Some(
                unique_temp_path("miser_test_catalog_seed", "json")
                    .display()
                    .to_string(),
            );
        });
        let catalog = Arc::clone(&state.catalog);
        let app = build_router(state);

        let payload =
            json!({"model":"auto","stream":true,"messages":[{"role":"user","content":"hi"}]});
        for failures in 1..=2 {
            let request = axum::http::Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("Content-Type", "application/json")
                .header("Authorization", "Bearer secret-admin")
                .body(Body::from(payload.to_string()))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "headers arrive before the failure"
            );
            assert!(response.into_body().collect().await.is_err());
            let status = catalog.summary_json();
            assert!(
                status["tiers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tier| { tier["consecutive_failures"] == json!(failures) }),
                "a successful status must not reset the streak before the body completes: {status}"
            );
        }
    }

    /// A rejected upstream call must not be billed to the key's budget.
    ///
    /// The non-streaming error path falls through to the same block that
    /// charges for streaming, so the charge introduced there also fired for
    /// 4xx/5xx responses. A client could drain its own monthly cap with requests
    /// the provider refused, and a transient upstream incident would leave the
    /// key hard-`402` for the rest of the month long after the provider
    /// recovered -- which is the opposite of what a budget cap is for.
    #[tokio::test]
    async fn a_rejected_upstream_call_is_not_charged() {
        let upstream = spawn_mock_upstream_failing_after(0, "application/json", None).await;
        let mut state = test_state_with_upstream("", upstream.base_url.clone());
        state.config.price_per_1k_usd = Some(0.001);
        let (_id, raw) = state
            .auth
            .create_key_full("rejected", "-", vec![], None, Some(0.00015), None)
            .unwrap();
        let quotas = Arc::clone(&state.quotas);
        let app = build_router(state);

        for _ in 0..3 {
            let (status, body) = send(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(&raw),
                Some(json!({"model":"auto","max_tokens":32,"messages":[{"role":"user","content":"hi"}]})),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "the upstream error must still pass through: {body}"
            );
        }
        assert!(
            quotas.check_budget(&_id, 0.00015),
            "requests the provider rejected must not count against the budget"
        );
    }

    /// Tool *history* must exclude a request from the semantic cache too, not
    /// just a declared `tools` array.
    ///
    /// A client resuming an agentic loop commonly replays the transcript
    /// without re-declaring its tools, so the guard on `request.tools` alone let
    /// the original bug through one axis over: the tool-result text is folded
    /// into the embedding, making the turn look similar, while
    /// `QualityJudge::equivalent` still only compares the two last user
    /// messages. The client would get a prose answer with no `tool_calls` on a
    /// turn it expects a call from -- and `has_tool_history`'s Hard floor would
    /// be skipped too, since the cache answers before `effective_tier`.
    #[tokio::test]
    async fn tool_history_is_not_served_from_the_semantic_cache() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let mut state = test_state_with_upstream(TEST_COMPLETION_ADMIN, upstream.base_url.clone());
        state.config.cache.semantic_enabled = true;
        let app = build_router(state);

        // Turn 1: a plain question, no tools at all.
        let plain = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "what is the weather in Paris"}]
        });
        let (status, _, body) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(plain),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

        // Turn 2: the agentic loop resumes, replaying the transcript. Note the
        // absence of a `tools` array -- only the history marks it agentic.
        let resumed = json!({
            "model": "auto",
            "messages": [
                {"role": "user", "content": "what is the weather in Paris"},
                {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "get_weather", "arguments": "{}"}
                }]},
                // Empty content on purpose. The embedding is a bag of word
                // tokens over the joined message text, so a tool result
                // carrying real words adds tokens the first turn does not have
                // and drags the cosine below `similarity_threshold` -- at which
                // point this test would pass with the `has_tool_history` guard
                // deleted, and verify nothing. An empty result keeps the two
                // embeddings identical, so without the guard this turn really
                // would be served from the cache.
                {"role": "tool", "tool_call_id": "call_1", "content": ""}
            ]
        });
        let (status, headers, body) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(resumed),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            headers.get("x-miser-cache").and_then(|v| v.to_str().ok()),
            Some("miss"),
            "a turn carrying tool history must not be answered from the semantic cache"
        );
        assert_eq!(
            upstream.requests().await.len(),
            2,
            "the agentic turn must reach the upstream, not the cache"
        );
    }

    /// A tool-calling response must not be stored in the semantic cache.
    ///
    /// The lookup guard refuses to serve tool-bearing *requests*, but the store
    /// was unconditional. So a response carrying `tool_calls` was written and
    /// could later be replayed to a plain, tool-free turn — the mirror of the
    /// bug the guard fixed. The client would receive a `tool_calls` entry naming
    /// tools it never declared, and no tool result would ever arrive to
    /// continue the turn.
    #[tokio::test]
    async fn a_tool_calling_response_is_not_stored_in_the_semantic_cache() {
        // The mock has to vary its answer by request, or the second turn gets
        // the same body straight from upstream and the test proves nothing
        // about the cache. A tool-bearing request gets a `tool_calls` reply; a
        // tool-free one gets plain prose.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 16 * 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = if request.contains("\"tools\"") {
                    json!({
                        "id": "mock-completion", "object": "chat.completion",
                        "model": "test/trivial",
                        "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                            "role": "assistant", "content": Value::Null,
                            "tool_calls": [{"id": "call_1", "type": "function",
                                "function": {"name": "get_weather", "arguments": "{}"}}]
                        }}]
                    })
                } else {
                    json!({
                        "id": "mock-completion", "object": "chat.completion",
                        "model": "test/trivial",
                        "choices": [{"index": 0, "finish_reason": "stop", "message": {
                            "role": "assistant", "content": "It is 21C in Paris."
                        }}]
                    })
                }
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(response.as_bytes()).await;
            }
        });

        let mut state = test_state_with_upstream(TEST_COMPLETION_ADMIN, format!("http://{addr}"));
        state.config.cache.semantic_enabled = true;
        let app = build_router(state);

        // A tool-bearing request: the lookup guard lets it through to the
        // upstream, and the upstream answers with a tool call.
        let asking = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "what is the weather in Paris"}],
            "tools": [{
                "type": "function",
                "function": {"name": "get_weather", "parameters": {"type": "object"}}
            }]
        });
        let (status, _, body) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(asking),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let served: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            served["choices"][0]["message"]["tool_calls"].is_array(),
            "the upstream's tool call should have been relayed"
        );

        // A later tool-free turn with the same text. The embedding is built from
        // message content only, so this turn and the one above are *identical*
        // to the cache -- cosine 1.0, well past any threshold. Without the store
        // guard it is served the tool call.
        let plain = json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "what is the weather in Paris"}]
        });
        let (status, headers, body) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(plain),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_ne!(
            headers.get("x-miser-cache").and_then(|v| v.to_str().ok()),
            Some("hit-semantic"),
            "a tool-free turn must not be served a cached tool call"
        );
        let served: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            served["choices"][0]["message"]["tool_calls"].is_null(),
            "a tool-free turn must never receive tool_calls"
        );
    }

    /// A configured `request_timeout_ms` must still bound the request and
    /// surface the typed 408 JSON error rather than hang.
    #[tokio::test]
    async fn configured_request_timeout_enforced_with_typed_408() {
        let upstream = spawn_mock_upstream(
            Duration::from_secs(3),
            StatusCode::OK,
            "application/json",
            None,
        )
        .await;
        let mut state = test_state_with_upstream(TEST_COMPLETION_ADMIN, upstream.base_url.clone());
        state
            .config
            .extra
            .insert("request_timeout_ms".into(), json!(500));
        let app = build_router(state);
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hello"}]});

        let started = Instant::now();
        let (status, headers, bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(payload),
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(response_header(&headers, "x-miser-judge"), Some("not-run"));
        assert!(
            elapsed < Duration::from_secs(3),
            "took {elapsed:?}; the timeout did not fire before the upstream replied"
        );
        let body: Value = serde_json::from_slice(&bytes).expect("408 body must be JSON");
        assert_eq!(body["error"]["message"], "request timed out");
    }

    /// Streaming passthrough: an `auto` streaming request relays the
    /// upstream SSE stream and carries the routing headers.
    #[tokio::test]
    async fn streams_hold_global_and_key_slots_until_body_drop() {
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some(
                "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\ndata: [DONE]\n\n"
                    .into(),
            ),
        )
        .await;
        let state = test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
            config.extra.insert("concurrency_limit".into(), json!(2));
            config.extra.insert("request_timeout_ms".into(), json!(300));
            config.max_streams_per_key = 1;
        });
        let keys: Vec<_> = (0..3)
            .map(|_| {
                state
                    .auth
                    .create_key_with_quotas("streams", "-", vec![], None, None, None)
                    .unwrap()
            })
            .collect();
        let app = build_router(state);
        let open = |key: &str| {
            app.clone().oneshot(axum::http::Request::builder()
            .method("POST").uri("/v1/chat/completions")
            .header("Authorization", format!("Bearer {key}"))
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"model":"auto","stream":true,"messages":[{"role":"user","content":"hello"}]}"#)).unwrap())
        };
        let first = open(&keys[0]).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let per_key = open(&keys[0]).await.unwrap();
        assert_eq!(per_key.status(), StatusCode::TOO_MANY_REQUESTS);
        let second = open(&keys[1]).await.unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        let global = open(&keys[2]).await.unwrap();
        assert_eq!(global.status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(upstream.requests().await.len(), 2);
        drop(first);
        let reopened = open(&keys[0]).await.unwrap();
        assert_eq!(reopened.status(), StatusCode::OK);
        assert_eq!(upstream.requests().await.len(), 3);
        drop(second);
        assert!(reopened.into_body().collect().await.is_ok());
    }

    #[tokio::test]
    async fn buffered_upstream_body_cap_applies_with_dlp_off() {
        for status in [StatusCode::OK, StatusCode::SERVICE_UNAVAILABLE] {
            let upstream = spawn_mock_upstream(
                Duration::ZERO,
                status,
                "application/json",
                Some(json!({"message": "x".repeat(192)}).to_string()),
            )
            .await;
            let state =
                test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
                    config.max_buffered_response_bytes = 64;
                    config.dlp.mode = DlpMode::Off;
                });
            let (status, body) = send(
                build_router(state),
                "POST",
                "/v1/chat/completions",
                Some(TEST_COMPLETION_ADMIN),
                Some(user_prompt("hello")),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
            assert_eq!(body["error"]["code"], "upstream_response_too_large");
            assert_eq!(upstream.requests().await.len(), 1);
        }
    }

    #[tokio::test]
    async fn auto_streaming_relays_upstream_events() {
        let sse = concat!(
            "data: {\"id\":\"mock-chunk\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"}}]}\n\n",
            "data: {\"id\":\"mock-chunk\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some(sse.into()),
        )
        .await;
        let app = build_router(test_state_with_upstream(
            TEST_COMPLETION_ADMIN,
            upstream.base_url.clone(),
        ));
        let payload =
            json!({"model":"auto","stream":true,"messages":[{"role":"user","content":"hello"}]});

        let (status, headers, bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(payload),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("text/event-stream"),
            "stream content type must pass through"
        );
        let requests = upstream.requests().await;
        assert_eq!(requests.len(), 1);
        let tier_model = requests[0]["model"].as_str().unwrap_or_default();
        assert!(tier_model.starts_with("test/"));
        assert_eq!(
            headers.get("x-miser-model").and_then(|v| v.to_str().ok()),
            Some(tier_model),
            "x-miser-model must name the tier model the stream was routed to"
        );
        let body = String::from_utf8(bytes).unwrap();
        assert!(
            body.contains("\"delta\":{\"content\":\"Hello\"}"),
            "stream body must relay upstream events:\n{body}"
        );
        assert!(body.contains("data: [DONE]"));
    }

    /// The exact-match response cache: an identical repeat request is
    /// served from cache (`x-miser-cache: hit-exact`) without touching
    /// the upstream again.
    #[tokio::test]
    async fn identical_request_is_served_from_exact_cache() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let app = build_router(test_state_with_upstream(
            TEST_COMPLETION_ADMIN,
            upstream.base_url.clone(),
        ));
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});

        let (first_status, first_headers, first_bytes) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(
            first_headers
                .get("x-miser-cache")
                .and_then(|v| v.to_str().ok()),
            Some("miss")
        );

        let (second_status, second_headers, second_bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(payload),
        )
        .await;
        assert_eq!(second_status, StatusCode::OK);
        assert_eq!(
            second_headers
                .get("x-miser-cache")
                .and_then(|v| v.to_str().ok()),
            Some("hit-exact"),
            "an identical repeat request must be served from cache"
        );
        assert_eq!(first_bytes, second_bytes, "cached body must be identical");

        let requests = upstream.requests().await;
        assert_eq!(
            requests.len(),
            1,
            "the upstream must see only the first request; the replay is served from cache"
        );
    }

    /// Session continuity: once a conversation has been routed to a
    /// higher tier, a trivial follow-up in the same conversation stays on
    /// that tier instead of being downgraded.
    #[tokio::test]
    async fn session_continuity_keeps_conversation_on_higher_tier() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let mut state = test_state_with_upstream(TEST_COMPLETION_ADMIN, upstream.base_url.clone());
        state.config.session.enabled = true;
        let app = build_router(state);

        // Tools bump the effective tier; the session stores it.
        let tool_request = json!({
            "model":"auto",
            "user":"cont-1",
            "messages":[{"role":"user","content":"hi"}],
            "tools":[{"type":"function","function":{"name":"shell","description":"run a shell command"}}]
        });
        let (status, headers, _) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(tool_request),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let elevated_model = headers
            .get("x-miser-model")
            .and_then(|v| v.to_str().ok())
            .expect("x-miser-model on the first response")
            .to_string();
        assert!(elevated_model.starts_with("test/"), "{elevated_model}");

        // A trivial follow-up in the same conversation must stay on the
        // stored tier instead of being downgraded to trivial.
        let follow_up = json!({
            "model":"auto",
            "user":"cont-1",
            "messages":[{"role":"user","content":"hi"}]
        });
        let (status, headers, _) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(follow_up),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get("x-miser-model").and_then(|v| v.to_str().ok()),
            Some(elevated_model.as_str()),
            "session continuity must keep the conversation on the stored tier"
        );
    }

    /// A key's monthly budget cap is enforced after real spend is
    /// recorded: the first request succeeds, the next is rejected with
    /// 402 before reaching the upstream.
    #[tokio::test]
    async fn monthly_budget_exhaustion_returns_402() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let mut state = test_state_with_upstream("", upstream.base_url.clone());
        // Force a second upstream attempt so this exercises projected spend,
        // not the zero-cost cache-hit path.
        state.config.cache.enabled = false;
        state.config.price_per_1k_usd = Some(0.001);
        let raw = state
            .auth
            .create_key_with_quotas("budgeted", "-", vec![], None, Some(0.000090), None)
            .unwrap();
        let app = build_router(state);
        let payload =
            json!({"model":"auto","max_tokens":6,"messages":[{"role":"user","content":"hi"}]});

        let (first, _) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(first, StatusCode::OK);

        let (second, body) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload),
        )
        .await;
        assert_eq!(second, StatusCode::PAYMENT_REQUIRED, "{body}");
        assert_eq!(
            upstream.requests().await.len(),
            1,
            "the budget-exhausted request must be rejected before the upstream"
        );
    }

    /// Upstream failures pass through to the client with their status
    /// and error body, plus the routing diagnostics headers.
    #[tokio::test]
    async fn upstream_error_is_passed_through_with_routing_headers() {
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::SERVICE_UNAVAILABLE,
            "application/json",
            Some(r#"{"error":{"message":"upstream exploded"}}"#.into()),
        )
        .await;
        let app = build_router(test_state_with_upstream(
            TEST_COMPLETION_ADMIN,
            upstream.base_url.clone(),
        ));
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});

        let (status, headers, bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(TEST_COMPLETION_ADMIN),
            Some(payload),
        )
        .await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let body: Value =
            serde_json::from_slice(&bytes).expect("upstream error body must be relayed");
        assert_eq!(body["error"]["message"], "upstream exploded");
        assert!(
            headers.get("x-miser-model").is_some(),
            "routing diagnostics must accompany the relayed error"
        );
    }

    /// Usage attribution through the real completions path: the ledger
    /// must attribute the request to its key and bucket the SERVED model
    /// (never the requested "auto") in the summary.
    #[tokio::test]
    async fn completions_record_usage_with_served_model_and_key() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with_upstream("secret-admin", upstream.base_url.clone());
        let raw = state
            .auth
            .create_key_with_quotas("attributed", "cli-app", vec![], None, None, None)
            .unwrap();
        let key_id = state
            .auth
            .list_keys()
            .unwrap()
            .into_iter()
            .find(|k| k.owner == "attributed")
            .unwrap()
            .id;
        let app = build_router(state);
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});

        let (status, _, bytes) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );

        let (status, body) = send(
            app,
            "GET",
            "/admin/usage/summary?window=all",
            Some("secret-admin"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["requests"], 1, "{body}");
        let served = body["by_model"]
            .as_object()
            .expect("by_model present")
            .keys()
            .map(|k| k.to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            served,
            vec!["test/trivial"],
            "by_model must bucket the served tier model, got {served:?}"
        );
        assert!(
            body["by_key"][&key_id].is_object(),
            "the request must be attributed to its key: {body}"
        );
    }

    #[tokio::test]
    async fn models_endpoint_requires_a_client_or_admin_key_before_upstream() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let upstream = Router::new().route(
            "/models",
            get({
                let calls = Arc::clone(&calls);
                move || {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::Relaxed);
                        Json(json!({"data":[{"id":"mock-a"}]}))
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let state = test_state_with_upstream("secret-admin", format!("http://{address}"));
        let key = state
            .auth
            .create_key_with_quotas("discovery", "-", vec![], None, None, None)
            .unwrap();
        let app = build_router(state);
        for bearer in [None, Some("wrong")] {
            let (status, _) = send(app.clone(), "GET", "/v1/models", bearer, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        for bearer in [&key[..], "secret-admin"] {
            let (status, body) = send(app.clone(), "GET", "/v1/models", Some(bearer), None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["data"][0]["id"], "mock-a", "{body}");
        }
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        server.abort();
    }

    /// Drift guard: the shipped `config/miser.toml` must keep parsing
    /// into `GatewayConfig` and passing validation. Renamed fields, new
    /// required keys, or invalid values fail here before any deployment.
    #[test]
    fn shipped_config_parses_and_validates() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/miser.toml");
        let raw = std::fs::read_to_string(path).expect("shipped config/miser.toml is present");
        let config: GatewayConfig = toml::from_str(&raw).expect("shipped config parses");
        assert_eq!(
            validate_config(&config),
            Ok(()),
            "shipped config must pass validation"
        );
    }

    #[tokio::test]
    async fn metrics_endpoint_renders_and_counters_increment() {
        let mut state = test_state("secret-admin");
        state.metrics_key = Some("separate-scrape-key".into());
        let key = state
            .auth
            .create_key_with_quotas("client", "-", vec![], None, None, None)
            .unwrap();
        let app = build_router(state);
        for bearer in [None, Some(key.as_str())] {
            let (status, _) = send(app.clone(), "GET", "/metrics", bearer, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, content_type, body) =
            send_text(app.clone(), "GET", "/metrics", "separate-scrape-key").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, "text/plain; version=0.0.4");
        // Scalar families always render; vector families appear once used.
        assert!(body.contains("# HELP miser_cache_hits_total"), "{body}");
        assert!(
            !body.contains("miser_requests_total{route=\"/v1/chat/completions\""),
            "counter should be absent before traffic:\n{body}"
        );

        // A rejected completions request must bump the route/status counter.
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});
        let (status, _) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some("miser_bogus"),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _, body) = send_text(app, "GET", "/metrics", "secret-admin").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(concat!(
                "miser_requests_total{route=\"/v1/chat/completions\",",
                "status=\"401\"} 1"
            )),
            "counter did not increment:\n{body}"
        );
        assert!(
            body.contains("# HELP miser_request_duration_seconds"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn admin_failures_throttle_before_body_parsing_without_blocking_other_peers() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;
        let app = build_router(test_state("secret-admin"));
        let attempt = |peer: SocketAddr, bearer: &str| {
            axum::http::Request::builder()
                .method("POST")
                .uri("/admin/keys")
                .extension(ConnectInfo(peer))
                .header("Authorization", format!("Bearer {bearer}"))
                .header("Content-Type", "application/json")
                .body(Body::from("{"))
                .unwrap()
        };
        let peer = "192.0.2.1:1000".parse().unwrap();
        for _ in 0..request_auth::PEER_ATTEMPTS {
            let response = app.clone().oneshot(attempt(peer, "wrong")).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let same_ip_new_port = "192.0.2.1:2000".parse().unwrap();
        let limited = app
            .clone()
            .oneshot(attempt(same_ip_new_port, "wrong"))
            .await
            .unwrap();
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.headers()["retry-after"], "60");
        let second_peer = "192.0.2.2:1000".parse().unwrap();
        let parsed = app
            .oneshot(attempt(second_peer, "secret-admin"))
            .await
            .unwrap();
        assert_eq!(parsed.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn admin_endpoints_require_admin_key() {
        let app = build_router(test_state("secret-admin"));
        let (status, _) = send(
            app.clone(),
            "POST",
            "/admin/keys",
            None,
            Some(json!({"owner":"x"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = send(
            app.clone(),
            "POST",
            "/admin/keys",
            Some("wrong"),
            Some(json!({"owner":"x"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, body) = send(
            app,
            "POST",
            "/admin/keys",
            Some("secret-admin"),
            Some(json!({"owner":"x"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["key"].as_str().unwrap().starts_with("miser_"));
    }

    #[tokio::test]
    async fn completions_require_auth_after_last_client_key_is_deleted() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with_upstream("", upstream.base_url.clone());
        let (id, bearer) = state
            .auth
            .create_key_full("tester", "-", vec![], None, None, None)
            .unwrap();
        let keys = Arc::clone(&state.auth);
        let app = build_router(state);
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hello"}]});
        assert_eq!(
            send(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(&bearer),
                Some(payload.clone())
            )
            .await
            .0,
            StatusCode::OK,
        );
        keys.delete_key(&id).unwrap();
        for token in [None, Some(bearer.as_str())] {
            assert_eq!(
                send(
                    app.clone(),
                    "POST",
                    "/v1/chat/completions",
                    token,
                    Some(payload.clone())
                )
                .await
                .0,
                StatusCode::UNAUTHORIZED,
            );
        }
        assert_eq!(upstream.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn completions_reject_invalid_and_inactive_keys() {
        let state = test_state("");
        // Seed one valid key.
        let raw = state
            .auth
            .create_key_with_quotas("tester", "-", vec![], None, None, None)
            .unwrap();
        let app = build_router(state);
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});
        let (status, _) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some("miser_bogus"),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Valid key passes auth (upstream is unreachable → expect 502, not 401).
        let (status, _) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn rate_limit_enforcement_returns_429() {
        let state = test_state("");
        let raw = state
            .auth
            .create_key_with_quotas("limited", "-", vec![], Some(1), None, None)
            .unwrap();
        let app = build_router(state);
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});
        // First request consumes the window; upstream failure (502) comes after quota pass.
        let (first, _) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(first, StatusCode::BAD_GATEWAY);
        let (second, body) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload),
        )
        .await;
        assert_eq!(second, StatusCode::TOO_MANY_REQUESTS, "{body}");
    }

    /// The tier allowlist is an authorization control, so it has to bind on
    /// the cache short-circuit too. It used to be enforced only after
    /// classification, which a cache hit skips entirely: warm the cache with an
    /// unrestricted key, then let a second key restricted to Hard send the
    /// identical request, and it was served the cached Trivial body anyway. The
    /// sibling quota checks (rate limit, budget) were already hoisted above the
    /// cache, which is what made the omission look like an oversight rather
    /// than a decision.
    #[tokio::test]
    async fn a_cached_entry_is_not_served_to_a_key_barred_from_its_tier() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with_upstream("", upstream.base_url.clone());
        let app = build_router(state.clone());

        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});

        // An unrestricted key populates the cache. `hi` classifies as Trivial,
        // so the entry is recorded against the Trivial tier.
        let unrestricted = state
            .auth
            .create_key_with_quotas("warm", "-", vec![], None, None, None)
            .unwrap();
        let (status, body) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&unrestricted),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["model"], "test/trivial", "{body}");

        // A second key, allowed only the Hard tier, sends the identical request.
        // It classifies as Trivial, so the post-classification gate rejects it.
        let restricted = state
            .auth
            .create_key_with_quotas(
                "restricted",
                "-",
                vec!["hard".to_string()],
                None,
                None,
                None,
            )
            .unwrap();
        let (status, body) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&restricted),
            Some(payload),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a cache hit must not bypass the tier allowlist: {body}"
        );
    }

    /// A key with an empty allowlist is unrestricted, so a cache hit is served
    /// to it exactly as before. Guards against the allowlist check being too
    /// aggressive and quietly turning the cache off.
    #[tokio::test]
    async fn a_cached_entry_is_still_served_to_a_key_with_no_allowlist() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with_upstream("", upstream.base_url.clone());
        let app = build_router(state.clone());
        let key = state
            .auth
            .create_key_with_quotas("open", "-", vec![], None, None, None)
            .unwrap();
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});

        send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload.clone()),
        )
        .await;
        let (status, body) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // One upstream call for two requests: the second was served from cache,
        // so the unrestricted path is untouched by the allowlist check.
        assert_eq!(
            upstream.requests().await.len(),
            1,
            "the unrestricted key must still get the cached body"
        );
    }

    #[tokio::test]
    async fn tier_gating_returns_403_for_disallowed_tier() {
        let state = test_state("");
        let raw = state
            .auth
            .create_key_with_quotas("gated", "-", vec!["hard".to_string()], None, None, None)
            .unwrap();
        let app = build_router(state);
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});
        let (status, body) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&raw),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not allowed")
        );
    }

    /// Expired keys are rejected with 403, and admin rotation issues a new
    /// secret once while the old secret stops authenticating immediately.
    #[tokio::test]
    async fn usage_endpoints_gate_on_admin_and_report_attribution() {
        let state = Arc::new(test_state("secret-admin"));
        state.usage.record(&usage::UsageRecord {
            ts: unix_now(),
            key_id: "key_test".into(),
            client: "cli-app".into(),
            model: "test/hard".into(),
            requested_model: "auto".into(),
            tier: "hard".into(),
            prompt_tokens: 10,
            completion_tokens: 20,
            cost_usd: 0.03,
            latency_ms: 5,
            cached: false,
            status: 200,
            request_id: "r1".into(),
            judge_call: false,
        });
        let app = build_router((*state).clone());

        // Admin gate: unauthenticated access is rejected on every route.
        for uri in ["/admin/usage/summary", "/admin/usage/clients"] {
            let (status, _) = send(app.clone(), "GET", uri, None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        }

        // Summary reflects the attributed record.
        let (status, body) = send(
            app.clone(),
            "GET",
            "/admin/usage/summary?window=all",
            Some("secret-admin"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["requests"], 1, "{body}");
        assert_eq!(body["prompt_tokens"], 10);
        assert_eq!(body["completion_tokens"], 20);
        assert_eq!(body["by_model"]["test/hard"]["requests"], 1);
        assert_eq!(body["by_key"]["key_test"]["client"], "cli-app");
        assert_eq!(body["by_client"]["cli-app"]["requests"], 1);
        assert_eq!(body["by_day"].as_object().map(|d| d.len()), Some(1));

        // Client rollup lists the client bucket.
        let (status, body) = send(
            app.clone(),
            "GET",
            "/admin/usage/clients?window=all",
            Some("secret-admin"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["clients"][0]["client"], "cli-app");
        assert_eq!(body["clients"][0]["cost_usd"], 0.03);

        // Per-key detail 404s for unknown ids…
        let (status, _) = send(
            app.clone(),
            "GET",
            "/admin/usage/keys/key_missing",
            Some("secret-admin"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // …and works for a real key, including create → list → detail flow.
        let (status, body) = send(
            app.clone(),
            "POST",
            "/admin/keys",
            Some("secret-admin"),
            Some(json!({"owner": "o", "client": "cli2"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["id"].as_str().is_some(), "create must return id");
        let key_id = body["id"].as_str().unwrap().to_string();
        let (status, body) = send(
            app,
            "GET",
            &format!("/admin/usage/keys/{key_id}"),
            Some("secret-admin"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["requests"], 0);
    }

    /// Expired keys are rejected with 403, and admin rotation issues a new
    /// secret once while the old secret stops authenticating immediately.
    #[tokio::test]
    async fn expired_keys_rejected_and_rotation_invalidates_old_secret() {
        let state = test_state("secret-admin");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let expired_raw = state
            .auth
            .create_key_with_quotas("stale", "-", vec![], None, None, Some(now - 10))
            .unwrap();
        let active_raw = state
            .auth
            .create_key_with_quotas("current", "-", vec![], None, None, None)
            .unwrap();
        let active_id = state
            .auth
            .list_keys()
            .unwrap()
            .into_iter()
            .find(|k| k.owner == "current")
            .unwrap()
            .id;
        let app = build_router(state);
        let payload = json!({"model":"auto","messages":[{"role":"user","content":"hi"}]});

        // Expired key → 403 with an explicit message.
        let (status, body) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&expired_raw),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("expired"),
            "{body}"
        );

        // Rotation requires the admin key.
        let (status, _) = send(
            app.clone(),
            "POST",
            &format!("/admin/keys/{active_id}/rotate"),
            Some(&active_raw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Admin rotation returns a fresh one-time secret.
        let (status, body) = send(
            app.clone(),
            "POST",
            &format!("/admin/keys/{active_id}/rotate"),
            Some("secret-admin"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rotated_raw = body["key"]
            .as_str()
            .expect("rotated key in response")
            .to_string();
        assert!(rotated_raw.starts_with("miser_"));
        assert_ne!(rotated_raw, active_raw);

        // The old secret is dead; the new one passes auth (502 = upstream).
        let (status, _) = send(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&active_raw),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&rotated_raw),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }

    /// Creating a key with a future `expires_at` via the admin API works
    /// and the raw secret is returned once.
    #[tokio::test]
    async fn create_key_accepts_optional_expiry() {
        let state = test_state("secret-admin");
        let app = build_router(state);
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 60;
        let (status, body) = send(
            app,
            "POST",
            "/admin/keys",
            Some("secret-admin"),
            Some(json!({"owner":"temporary","expires_at": expires_at})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["key"].as_str().unwrap().starts_with("miser_"));
    }

    /// Delivering SIGTERM to our own process must complete the shutdown
    /// future handed to `with_graceful_shutdown`.
    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_completes_shutdown_signal_future() {
        use std::time::Duration;

        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .expect("install SIGINT handler");
        let shutdown = std::pin::pin!(wait_for_shutdown_signal(&mut terminate, &mut interrupt));
        // Give the signal handler a moment to register before delivery.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let status = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .expect("failed to run kill");
        assert!(status.success(), "failed to deliver SIGTERM");
        tokio::time::timeout(Duration::from_secs(5), shutdown)
            .await
            .expect("SIGTERM should complete the shutdown future");
    }

    // ------------------------------------------------------------------
    // DLP acceptance tests (Phase 1)
    // ------------------------------------------------------------------

    fn dlp_config(mode: &str, default_policy: &str, policies: Value) -> miser_types::DlpConfig {
        serde_json::from_value(json!({
            "mode": mode,
            "default_policy": default_policy,
            "policies": policies,
        }))
        .expect("dlp config parses")
    }

    async fn create_dlp_key(
        app: &Router,
        admin: &str,
        policy: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut body = json!({"owner": "dlp-test", "client": "dlp"});
        if let Some(policy) = policy {
            body["dlp_policy"] = json!(policy);
        }
        send(app.clone(), "POST", "/admin/keys", Some(admin), Some(body)).await
    }

    async fn dlp_key(app: &Router, admin: &str, policy: Option<&str>) -> String {
        let (status, body) = create_dlp_key(app, admin, policy).await;
        assert_eq!(status, StatusCode::OK, "create key: {body}");
        body["key"].as_str().expect("raw key").to_string()
    }

    fn chat_completion_with_content(content: &str) -> String {
        serde_json::to_string(&json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "created": 0,
            "model": "test/model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
        }))
        .unwrap()
    }

    fn sse_chat_body(chunks: &[&str]) -> String {
        let mut body = String::new();
        for (index, content) in chunks.iter().enumerate() {
            let frame = json!({
                "id": "mock-chunk",
                "object": "chat.completion.chunk",
                "choices": [{
                    "index": 0,
                    "delta": {"content": content},
                    "finish_reason": if index + 1 == chunks.len() { json!("stop") } else { Value::Null }
                }]
            });
            body.push_str("data: ");
            body.push_str(&serde_json::to_string(&frame).unwrap());
            body.push_str("\n\n");
        }
        body.push_str("data: [DONE]\n\n");
        body
    }

    fn user_prompt(content: &str) -> Value {
        json!({"model": "auto", "messages": [{"role": "user", "content": content}]})
    }

    fn response_header<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name).and_then(|v| v.to_str().ok())
    }

    #[tokio::test]
    async fn dlp_off_mode_is_a_noop() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "off",
                "strict",
                json!({
                    "strict": {
                        "direction": "input",
                        "on_match": "block",
                        "rules": {"ssn": {"action": "block", "severity": "critical"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let (status, headers, _) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(user_prompt("my ssn is 123-45-6789")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(response_header(&headers, "x-miser-dlp").is_none());
        let reqs = upstream.requests().await;
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["messages"][0]["content"], "my ssn is 123-45-6789");
    }

    #[tokio::test]
    async fn dlp_worker_saturation_fails_closed_only_for_enforcement() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        for (mode, expected) in [
            ("enforce", StatusCode::SERVICE_UNAVAILABLE),
            ("monitor", StatusCode::OK),
        ] {
            let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
                config.dlp = dlp_config(
                    mode,
                    "standard",
                    json!({"standard":{
                        "direction":"input", "rules":{"fixture":{"pattern":"private-reference","action":"block"}}
                    }}),
                );
            });
            let held: Vec<_> = std::iter::from_fn(|| state.dlp_cpu.reserve().ok()).collect();
            assert!(!held.is_empty());
            let app = build_router(state);
            let (ready, _) = send(app.clone(), "GET", "/health/ready", None, None).await;
            assert_eq!(ready, StatusCode::OK);
            let (status, body) = send(
                app,
                "POST",
                "/v1/chat/completions",
                Some("admin-secret"),
                Some(user_prompt("private-reference")),
            )
            .await;
            assert_eq!(status, expected, "{body}");
            if mode == "enforce" {
                assert_eq!(body["error"]["code"], "dlp_scan_unavailable");
                assert!(upstream.requests().await.is_empty());
            }
            drop(held);
        }
        let sent = upstream.requests().await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["messages"][0]["content"], "private-reference");
    }

    #[tokio::test]
    async fn dlp_monitor_mode_tags_without_altering() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "monitor",
                "standard",
                json!({
                    "standard": {
                        "direction": "input",
                        "on_match": "block",
                        "rules": {"ssn": {"action": "block", "severity": "critical"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let (status, headers, _) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(user_prompt("my ssn is 123-45-6789")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("tagged"));
        let reqs = upstream.requests().await;
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["messages"][0]["content"], "my ssn is 123-45-6789");
    }

    #[tokio::test]
    async fn dlp_enforce_blocks_sensitive_input() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "strict",
                json!({
                    "strict": {
                        "direction": "input",
                        "on_match": "block",
                        "rules": {"ssn": {"action": "block", "severity": "critical"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let (status, _headers, bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(user_prompt("my ssn is 123-45-6789")),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("dlp_blocked"), "{text}");
        assert!(!text.contains("123-45-6789"), "raw SSN leaked: {text}");
        assert_eq!(upstream.requests().await.len(), 0);
    }

    #[tokio::test]
    async fn structured_request_text_is_enforced_before_forwarding() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let marker = "synthetic-private-reference";
        let request = json!({"model":"auto","messages":[
            {"role":"user","content":"Use the schema"},
            {"role":"assistant","reasoning_content":marker,"content":[{"type":"refusal","refusal":marker}]}
        ],"prediction":{"type":"content","content":marker},
            "response_format":{"type":"json_schema","json_schema":{"name":"result","schema":{"description":marker}}},
            "tools":[{"type":"function","function":{"name":"fixture","parameters":{"description":marker}}}]
        });
        for (action, expected) in [("block", StatusCode::FORBIDDEN), ("redact", StatusCode::OK)] {
            let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
                config.dlp = dlp_config(
                    "enforce",
                    "standard",
                    json!({"standard":{
                        "direction":"input", "rules":{"fixture":{"pattern":marker,"action":action}}
                    }}),
                );
            });
            let app = build_router(state);
            let key = dlp_key(&app, "admin-secret", None).await;
            let (status, headers, body) = send_raw(
                app,
                "POST",
                "/v1/chat/completions",
                Some(&key),
                Some(request.clone()),
            )
            .await;
            assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
            assert_eq!(
                response_header(&headers, "x-miser-dlp"),
                Some(if action == "block" {
                    "blocked"
                } else {
                    "redacted"
                })
            );
            assert!(!String::from_utf8_lossy(&body).contains(marker));
        }
        let calls = upstream.requests().await;
        assert_eq!(calls.len(), 1);
        for path in [
            "/messages/1/reasoning_content",
            "/messages/1/content/0/refusal",
            "/prediction/content",
            "/response_format/json_schema/schema/description",
            "/tools/0/function/parameters/description",
        ] {
            assert_eq!(
                calls[0].pointer(path).and_then(Value::as_str),
                Some("[REDACTED:fixture]"),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn dlp_enforce_redacts_input_before_upstream_and_cache() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({
                    "standard": {
                        "direction": "input",
                        "on_match": "redact",
                        "rules": {"email": {"action": "redact", "severity": "medium"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let payload = user_prompt("please email alice@example.com today");
        let (status, headers, _) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("redacted"));
        let (status2, headers2, _) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload),
        )
        .await;
        assert_eq!(status2, StatusCode::OK);
        assert_eq!(response_header(&headers2, "x-miser-dlp"), Some("redacted"));
        assert_eq!(
            response_header(&headers2, "x-miser-cache"),
            Some("hit-exact"),
            "the sanitized request must still hit the exact cache"
        );
        let reqs = upstream.requests().await;
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0]["messages"][0]["content"],
            "please email [REDACTED:email] today"
        );
    }

    #[tokio::test]
    async fn dlp_enforce_tags_matching_input_without_altering() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({
                    "standard": {
                        "direction": "input",
                        "on_match": "tag",
                        "rules": {"phone": {"action": "tag", "severity": "low"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let (status, headers, _) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(user_prompt("call 555-123-4567")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("tagged"));
        let reqs = upstream.requests().await;
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["messages"][0]["content"], "call 555-123-4567");
    }

    #[tokio::test]
    async fn dlp_enforce_redacts_custom_pattern() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "custom",
                json!({
                    "custom": {
                        "direction": "input",
                        "on_match": "redact",
                        "rules": {
                            "ticket_id": {
                                "pattern": "TICKET-\\d{6}",
                                "action": "redact",
                                "severity": "low"
                            }
                        }
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let (status, headers, _) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(user_prompt("ref TICKET-123456 please")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("redacted"));
        let reqs = upstream.requests().await;
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0]["messages"][0]["content"],
            "ref [REDACTED:ticket_id] please"
        );
    }

    #[tokio::test]
    async fn dlp_enforce_redacts_output_and_caches_sanitized_response() {
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "application/json",
            Some(chat_completion_with_content("contact alice@example.com")),
        )
        .await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "both",
                json!({
                    "both": {
                        "direction": "both",
                        "on_match": "redact",
                        "rules": {"email": {"action": "redact", "severity": "medium"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let payload = user_prompt("hello");
        let (status, headers, bytes) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: Value = serde_json::from_slice(&bytes).expect("json response");
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "contact [REDACTED:email]"
        );
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("redacted"));

        let (status2, headers2, bytes2) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload),
        )
        .await;
        assert_eq!(status2, StatusCode::OK);
        assert_eq!(
            response_header(&headers2, "x-miser-cache"),
            Some("hit-exact")
        );
        let body2: Value = serde_json::from_slice(&bytes2).expect("json response");
        assert_eq!(
            body2["choices"][0]["message"]["content"],
            "contact [REDACTED:email]"
        );
        assert_eq!(upstream.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn dlp_enforce_blocks_sensitive_output_and_does_not_cache_it() {
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "application/json",
            Some(chat_completion_with_content("the ssn is 123-45-6789")),
        )
        .await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "both",
                json!({
                    "both": {
                        "direction": "both",
                        "on_match": "block",
                        "rules": {"ssn": {"action": "block", "severity": "critical"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let payload = user_prompt("hello");
        let (status, _headers, bytes) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("dlp_blocked_output"), "{text}");
        assert!(!text.contains("123-45-6789"), "raw SSN leaked: {text}");

        let (status2, _, _) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload),
        )
        .await;
        assert_eq!(status2, StatusCode::FORBIDDEN);
        assert_eq!(
            upstream.requests().await.len(),
            2,
            "a blocked response must not be cached"
        );
    }

    #[tokio::test]
    async fn dlp_policy_is_resolved_per_api_key() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({
                    "standard": {
                        "direction": "input",
                        "on_match": "redact",
                        "rules": {"email": {"action": "redact", "severity": "medium"}}
                    },
                    "strict": {
                        "direction": "input",
                        "on_match": "block",
                        "rules": {"email": {"action": "block", "severity": "high"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let standard_key = dlp_key(&app, "admin-secret", Some("standard")).await;
        let strict_key = dlp_key(&app, "admin-secret", Some("strict")).await;
        let payload = user_prompt("mail me at alice@example.com");

        let (status_a, headers_a, _) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&standard_key),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status_a, StatusCode::OK);
        assert_eq!(response_header(&headers_a, "x-miser-dlp"), Some("redacted"));

        let (status_b, _headers_b, bytes_b) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&strict_key),
            Some(payload),
        )
        .await;
        assert_eq!(status_b, StatusCode::FORBIDDEN);
        assert!(String::from_utf8_lossy(&bytes_b).contains("dlp_blocked"));

        let reqs = upstream.requests().await;
        assert_eq!(reqs.len(), 1, "the blocked key must not reach upstream");
        assert_eq!(
            reqs[0]["messages"][0]["content"],
            "mail me at [REDACTED:email]"
        );
    }

    #[tokio::test]
    async fn dlp_tighter_output_policy_does_not_reuse_a_permissive_keys_cache() {
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "application/json",
            Some(chat_completion_with_content("the ssn is 123-45-6789")),
        )
        .await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "open",
                json!({
                    "open": {"direction": "input", "on_match": "allow", "rules": {}},
                    "strict": {
                        "direction": "both",
                        "on_match": "block",
                        "rules": {"ssn": {"action": "block", "severity": "critical"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let open_key = dlp_key(&app, "admin-secret", Some("open")).await;
        let strict_key = dlp_key(&app, "admin-secret", Some("strict")).await;
        let payload = user_prompt("hello");

        let (status_a, _headers_a, bytes_a) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&open_key),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status_a, StatusCode::OK);
        assert!(String::from_utf8_lossy(&bytes_a).contains("123-45-6789"));

        let (status_b, _headers_b, bytes_b) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&strict_key),
            Some(payload),
        )
        .await;
        assert_eq!(status_b, StatusCode::FORBIDDEN);
        let text_b = String::from_utf8_lossy(&bytes_b);
        assert!(text_b.contains("dlp_blocked_output"), "{text_b}");
        assert!(!text_b.contains("123-45-6789"), "raw SSN leaked: {text_b}");
        assert_eq!(upstream.requests().await.len(), 2);
    }

    #[tokio::test]
    async fn disabling_cache_disables_exact_hits_too() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
            config.cache.enabled = false
        });
        let app = build_router(state);
        for _ in 0..2 {
            let (status, headers, _) = send_raw(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(TEST_COMPLETION_ADMIN),
                Some(user_prompt("hello")),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(response_header(&headers, "x-miser-cache"), Some("miss"));
        }
        assert_eq!(upstream.requests().await.len(), 2);
    }

    #[tokio::test]
    async fn dlp_policy_reload_invalidates_exact_and_semantic_results() {
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "application/json",
            Some(chat_completion_with_content("review-marker")),
        )
        .await;
        let mut state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({
                    "standard": {"direction": "output", "rules": {"fixture": {"pattern": "review-marker", "action": "redact"}}}
                }),
            );
        });
        state.config.cache.semantic_enabled = true;
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let first = user_prompt("what is the weather in paris");
        let equivalent = user_prompt("what  is  the  weather  in  paris");
        for (payload, cache) in [
            (&first, "miss"),
            (&first, "hit-exact"),
            (&equivalent, "hit-semantic"),
        ] {
            let (status, headers, body) = send_raw(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(&key),
                Some(payload.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(response_header(&headers, "x-miser-cache"), Some(cache));
            assert!(String::from_utf8_lossy(&body).contains("[REDACTED:fixture]"));
        }
        let (changed, _) = send(app.clone(), "PUT", "/admin/dlp/policies/standard", Some("admin-secret"), Some(json!({
            "direction": "output", "rules": {"fixture": {"pattern": "review-marker", "action": "block"}}
        }))).await;
        assert_eq!(changed, StatusCode::OK);
        for payload in [first, equivalent] {
            let (status, headers, _) = send_raw(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(&key),
                Some(payload),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(response_header(&headers, "x-miser-dlp"), Some("blocked"));
        }
        assert_eq!(upstream.requests().await.len(), 3);
    }

    #[tokio::test]
    async fn dlp_rejects_buffered_wire_bytes_before_scanning_envelope() {
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "application/json",
            Some(
                json!({"choices":[{"message":{"content":"ok"}}],"metadata":"x".repeat(65_536)})
                    .to_string(),
            ),
        )
        .await;
        let app = build_router(test_state_with(
            TEST_COMPLETION_ADMIN,
            upstream.base_url.clone(),
            |config| {
                config.dlp = dlp_config(
                    "enforce",
                    "output",
                    json!({"output": {
                        "direction":"output", "rules":{"email":{"action":"block"}}
                    }}),
                );
                config.dlp.max_scan_bytes = 64;
            },
        ));
        for stream in [false, true] {
            let mut request = user_prompt("hi");
            request["stream"] = json!(stream);
            let (status, body) = send(
                app.clone(),
                "POST",
                "/v1/chat/completions",
                Some(TEST_COMPLETION_ADMIN),
                Some(request),
            )
            .await;
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(body["error"]["code"], "dlp_scan_limit_exceeded");
        }
    }

    #[tokio::test]
    async fn dlp_buffered_stream_charges_reported_usage_even_when_blocked() {
        let usage = json!({"prompt_tokens": 2, "completion_tokens": 3});
        for (kind, payload, expected) in [
            (
                "text/event-stream; charset=utf-8",
                format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"review-marker\"}}}}]}}\n\ndata: {{\"usage\":{usage},\"choices\":[]}}\n\ndata: [DONE]\n\n"
                ),
                StatusCode::FORBIDDEN,
            ),
            (
                "application/json",
                json!({"usage": usage, "choices":[{"message":{"content":"ordinary response"}}]})
                    .to_string(),
                StatusCode::OK,
            ),
        ] {
            let upstream =
                spawn_mock_upstream(Duration::ZERO, StatusCode::OK, kind, Some(payload)).await;
            let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
                config.price_per_1k_usd = Some(0.001);
                config.dlp = dlp_config(
                    "enforce",
                    "output",
                    json!({
                        "output": {"direction": "output", "rules": {"fixture": {"pattern": "review-marker", "action": "block"}}}
                    }),
                );
            });
            let (id, key) = state
                .auth
                .create_key_full("metered", "-", vec![], None, Some(0.00010), None)
                .unwrap();
            let usage_ledger = Arc::clone(&state.usage);
            let app = build_router(state);
            for _ in 0..2 {
                let mut request = user_prompt("hello");
                request["stream"] = json!(true);
                request["max_tokens"] = json!(5);
                let (status, _, _) = send_raw(
                    app.clone(),
                    "POST",
                    "/v1/chat/completions",
                    Some(&key),
                    Some(request),
                )
                .await;
                assert_eq!(status, expected, "{kind}");
            }
            let used = usage_ledger.summarize(None, Some(&id), None);
            assert_eq!((used.prompt_tokens, used.completion_tokens), (4, 6));
            assert_eq!(upstream.requests().await.len(), 2);
        }
    }

    #[tokio::test]
    async fn dlp_enforce_redacts_streamed_output_across_chunks() {
        let sse = sse_chat_body(&["contact alice@exa", "mple.com now"]);
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some(sse),
        )
        .await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "both",
                json!({
                    "both": {
                        "direction": "both",
                        "on_match": "redact",
                        "rules": {"email": {"action": "redact", "severity": "medium"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let payload = json!({
            "model": "auto",
            "stream": true,
            "messages": [{"role": "user", "content": "hello"}]
        });
        let (status, headers, bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response_header(&headers, "content-type"),
            Some("text/event-stream")
        );
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("redacted"));
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("alice@example.com"),
            "raw email leaked: {text}"
        );
        assert!(text.contains("[REDACTED:email]"), "{text}");
        assert!(text.contains("[DONE]"), "{text}");
        assert_eq!(upstream.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn dlp_enforce_blocks_streamed_output_before_headers() {
        let sse = sse_chat_body(&["my ssn is 123-", "45-6789"]);
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some(sse),
        )
        .await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "both",
                json!({
                    "both": {
                        "direction": "both",
                        "on_match": "block",
                        "rules": {"ssn": {"action": "block", "severity": "critical"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let payload = json!({
            "model": "auto",
            "stream": true,
            "messages": [{"role": "user", "content": "hello"}]
        });
        let (status, headers, bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("blocked"));
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("dlp_blocked_output"), "{text}");
        assert!(!text.contains("123-45-6789"), "raw SSN leaked: {text}");
        assert_eq!(upstream.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn dlp_monitor_stream_reports_tagged_without_altering() {
        let sse = sse_chat_body(&["my ssn is 123-", "45-6789"]);
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some(sse.clone()),
        )
        .await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "monitor",
                "both",
                json!({
                    "both": {
                        "direction": "both",
                        "on_match": "block",
                        "rules": {"ssn": {"action": "block", "severity": "critical"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let payload = json!({
            "model": "auto",
            "stream": true,
            "messages": [{"role": "user", "content": "hello"}]
        });
        let (status, headers, bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("tagged"));
        assert_eq!(bytes, sse.as_bytes());
        assert_eq!(upstream.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn dlp_non_json_object_output_fails_closed_only_when_enforced() {
        for (mode, direction, payload, expected) in [
            (
                "enforce",
                "both",
                "upstream diagnostic",
                StatusCode::BAD_GATEWAY,
            ),
            (
                "enforce",
                "output",
                "\"upstream diagnostic\"",
                StatusCode::BAD_GATEWAY,
            ),
            ("enforce", "input", "upstream diagnostic", StatusCode::OK),
            ("monitor", "both", "upstream diagnostic", StatusCode::OK),
            ("off", "both", "upstream diagnostic", StatusCode::OK),
        ] {
            let upstream = spawn_mock_upstream(
                Duration::ZERO,
                StatusCode::OK,
                "application/json",
                Some(payload.into()),
            )
            .await;
            let state =
                test_state_with(TEST_COMPLETION_ADMIN, upstream.base_url.clone(), |config| {
                    config.dlp = dlp_config(
                        mode,
                        "standard",
                        json!({
                            "standard": {
                                "direction": direction,
                                "rules": {"email": {"action": "redact"}}
                            }
                        }),
                    );
                });
            let (status, _, body) = send_raw(
                build_router(state),
                "POST",
                "/v1/chat/completions",
                Some(TEST_COMPLETION_ADMIN),
                Some(user_prompt("hello")),
            )
            .await;
            assert_eq!(status, expected, "{mode}/{direction}: {payload}");
            if expected == StatusCode::BAD_GATEWAY {
                let error: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(error["error"]["code"], "dlp_scan_failed");
                assert!(!String::from_utf8_lossy(&body).contains("upstream diagnostic"));
            } else {
                assert_eq!(body, payload.as_bytes());
            }
        }
    }

    #[tokio::test]
    async fn dlp_malformed_sse_output_fails_closed() {
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some("data: not-json\n\n".to_string()),
        )
        .await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "both",
                json!({
                    "both": {
                        "direction": "both",
                        "on_match": "redact",
                        "rules": {"email": {"action": "redact", "severity": "medium"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let payload = json!({
            "model": "auto",
            "stream": true,
            "messages": [{"role": "user", "content": "hello"}]
        });
        let (status, _headers, bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("dlp_scan_failed"), "{text}");
    }

    #[tokio::test]
    async fn dlp_enforce_streaming_allowed_for_input_only_policy() {
        let sse = concat!(
            "data: {\"id\":\"mock-chunk\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"}}]}\n\n",
            "data: {\"id\":\"mock-chunk\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let upstream = spawn_mock_upstream(
            Duration::ZERO,
            StatusCode::OK,
            "text/event-stream",
            Some(sse.to_string()),
        )
        .await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "input_only",
                json!({
                    "input_only": {
                        "direction": "input",
                        "on_match": "block",
                        "rules": {"ssn": {"action": "block", "severity": "critical"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let payload = json!({
            "model": "auto",
            "stream": true,
            "messages": [{"role": "user", "content": "hello"}]
        });
        let (status, headers, bytes) = send_raw(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response_header(&headers, "content-type"),
            Some("text/event-stream")
        );
        let body = String::from_utf8_lossy(&bytes);
        assert!(body.contains("Hello"), "{body}");
        assert_eq!(upstream.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn dlp_admin_rejects_unknown_policy_and_accepts_known() {
        let state = test_state_with("admin-secret", "http://127.0.0.1:9".to_string(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({
                    "standard": {
                        "direction": "input",
                        "on_match": "redact",
                        "rules": {"email": {"action": "redact", "severity": "medium"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let (status, body) = create_dlp_key(&app, "admin-secret", Some("missing")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status_ok, body_ok) = create_dlp_key(&app, "admin-secret", Some("standard")).await;
        assert_eq!(status_ok, StatusCode::OK, "{body_ok}");
    }

    #[tokio::test]
    async fn dlp_admin_hot_updates_policy_and_rolls_back() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({
                    "standard": {
                        "direction": "input",
                        "on_match": "redact",
                        "rules": {"email": {"action": "redact", "severity": "medium"}}
                    }
                }),
            );
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let email = concat!("alice", "@", "example.com");
        let payload = user_prompt(&format!("mail {email}"));
        let (status, headers, _) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("redacted"));
        assert_eq!(upstream.requests().await.len(), 1);

        let (status, body) = send(
            app.clone(),
            "PUT",
            "/admin/dlp/policies/strict",
            Some("admin-secret"),
            Some(json!({
                "direction": "input",
                "on_match": "block",
                "rules": {"email": {"action": "block", "severity": "high"}}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["policies"]["strict"]["rules"]["email"]["action"],
            "block"
        );

        let (status, body) = send(
            app.clone(),
            "PATCH",
            "/admin/dlp",
            Some("admin-secret"),
            Some(json!({"default_policy": "strict"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["default_policy"], "strict");

        let (status, headers, bytes) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("blocked"));
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("dlp_blocked"), "{text}");
        assert_eq!(upstream.requests().await.len(), 1);

        let (status, _) = send(
            app.clone(),
            "PUT",
            "/admin/dlp/policies/broken",
            Some("admin-secret"),
            Some(json!({
                "direction": "input",
                "rules": {"x": {"pattern": "("}}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, config) =
            send(app.clone(), "GET", "/admin/dlp", Some("admin-secret"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(config["policies"].get("broken").is_none());

        let (status, versions) = send(
            app.clone(),
            "GET",
            "/admin/dlp/versions",
            Some("admin-secret"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(versions["versions"].as_array().unwrap().len() >= 3);

        let (status, rolled) = send(
            app.clone(),
            "POST",
            "/admin/dlp/rollback",
            Some("admin-secret"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{rolled}");
        assert_eq!(rolled["default_policy"], "standard");
        assert!(
            rolled["policies"].get("strict").is_some(),
            "rollback restores the previous policy set"
        );

        let (status, headers, _) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("redacted"));

        let (status, _) = send(
            app.clone(),
            "DELETE",
            "/admin/dlp/policies/standard",
            Some("admin-secret"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, audit) = send(
            app.clone(),
            "GET",
            "/admin/audit/verify",
            Some("admin-secret"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(audit["valid"], true);
    }

    #[tokio::test]
    async fn dlp_admin_replace_rejects_in_use_policy_and_simulates() {
        let state = test_state_with("admin-secret", "http://localhost:9".to_string(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({
                    "standard": {
                        "direction": "input",
                        "on_match": "redact",
                        "rules": {
                            "email": {"action": "redact", "severity": "medium"},
                            "ssn": {"action": "block", "severity": "critical"}
                        }
                    }
                }),
            );
        });
        let app = build_router(state);
        let _key = dlp_key(&app, "admin-secret", Some("standard")).await;
        let email = concat!("alice", "@", "example.com");

        let (status, policy) = send(
            app.clone(),
            "GET",
            "/admin/dlp/policies/standard",
            Some("admin-secret"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(policy["rules"]["email"]["action"], "redact");

        let replacement = json!({
            "mode": "enforce",
            "default_policy": "other",
            "max_scan_bytes": 1048576,
            "policies": {
                "other": {
                    "direction": "input",
                    "on_match": "redact",
                    "rules": {"email": {"action": "redact"}}
                }
            }
        });
        let (status, body) = send(
            app.clone(),
            "PUT",
            "/admin/dlp",
            Some("admin-secret"),
            Some(replacement),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (_, current) = send(app.clone(), "GET", "/admin/dlp", Some("admin-secret"), None).await;
        assert!(current["policies"].get("standard").is_some());

        let (status, simulated) = send(
            app.clone(),
            "POST",
            "/admin/dlp/simulate",
            Some("admin-secret"),
            Some(json!({
                "policy": "standard",
                "direction": "input",
                "text": format!("mail {email}")
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{simulated}");
        assert_eq!(simulated["action"], "redact");
        assert_eq!(simulated["findings"][0]["rule"], "email");
        assert_eq!(simulated["text"], json!("mail [REDACTED:email]"));

        let (status, blocked) = send(
            app.clone(),
            "POST",
            "/admin/dlp/simulate",
            Some("admin-secret"),
            Some(json!({
                "policy": "standard",
                "direction": "input",
                "text": "ssn 123-45-6789"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(blocked["action"], "block");
        assert!(blocked["text"].is_null());

        let (status, _) = send(
            app.clone(),
            "POST",
            "/admin/dlp/simulate",
            Some("admin-secret"),
            Some(json!({
                "policy": "standard",
                "direction": "sideways",
                "text": "hello"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn dlp_admin_endpoints_require_admin_key() {
        let app = build_router(test_state("admin-secret"));
        for (method, uri) in [
            ("GET", "/admin/dlp"),
            ("GET", "/admin/dlp/versions"),
            ("POST", "/admin/dlp/rollback"),
            ("POST", "/admin/dlp/reload"),
        ] {
            let body = if method == "POST" {
                Some(json!({}))
            } else {
                None
            };
            let (status, _) = send(app.clone(), method, uri, None, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn dlp_admin_authorizes_before_reading_request_bodies() {
        let app = build_router(test_state("admin-secret"));
        let tenant = dlp_key(&app, "admin-secret", None).await;
        for (bearer, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(tenant.as_str()), StatusCode::UNAUTHORIZED),
            (Some("admin-secret"), StatusCode::BAD_REQUEST),
        ] {
            let mut request = axum::http::Request::builder()
                .method("PATCH")
                .uri("/admin/dlp")
                .header("content-type", "application/json");
            if let Some(bearer) = bearer {
                request = request.header("authorization", format!("Bearer {bearer}"));
            }
            let body = Body::from_stream(futures_util::stream::once(async move {
                assert_eq!(
                    expected,
                    StatusCode::BAD_REQUEST,
                    "unauthorized body was polled"
                );
                Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{"))
            }));
            let result = app
                .clone()
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap();
            assert_eq!(result.status(), expected);
        }
    }

    #[tokio::test]
    async fn dlp_rollback_preserves_policy_bindings() {
        let state = test_state_with("admin-secret", "http://127.0.0.1:9".into(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({"standard":{"direction":"input"}}),
            );
        });
        let app = build_router(state);
        let (status, before) =
            send(app.clone(), "GET", "/admin/dlp", Some("admin-secret"), None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, after) = send(app.clone(), "PUT", "/admin/dlp/policies/strict", Some("admin-secret"), Some(json!({"direction":"input", "rules":{"fixture":{"pattern":"review-marker","action":"block"}}}))).await;
        assert_eq!(status, StatusCode::OK);
        let tenant = dlp_key(&app, "admin-secret", Some("strict")).await;
        let (status, _) = send(
            app.clone(),
            "POST",
            "/admin/dlp/rollback",
            Some("admin-secret"),
            Some(json!({"generation": before["generation"]})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (_, current) = send(app.clone(), "GET", "/admin/dlp", Some("admin-secret"), None).await;
        assert_eq!(current["generation"], after["generation"]);
        let (status, _) = send(
            app,
            "POST",
            "/v1/chat/completions",
            Some(&tenant),
            Some(user_prompt("review-marker")),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn dlp_events_use_the_mode_that_scanned_the_response() {
        let sentiel = spawn_mock_sentiel(StatusCode::OK).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let upstream = Router::new().route(
            "/chat/completions",
            post({
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                move || async move {
                    entered.notify_one();
                    release.notified().await;
                    Json(json!({"choices":[{"message":{"content":"review-marker"}}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let state = test_state_with("admin-secret", base_url, |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({"standard": {
                    "direction": "output", "rules": {"fixture": {"pattern": "review-marker", "action": "block"}}
                }}),
            );
            config.dlp.sentiel.enabled = true;
            config.dlp.sentiel.url = sentiel.url.clone();
        });
        let app = build_router(state);
        let in_flight = tokio::spawn(send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some("admin-secret"),
            Some(user_prompt("hello")),
        ));
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        let (status, changed) = send(
            app,
            "PATCH",
            "/admin/dlp",
            Some("admin-secret"),
            Some(json!({"mode":"monitor"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(changed["mode"], "monitor");
        release.notify_one();
        assert_eq!(in_flight.await.unwrap().0, StatusCode::FORBIDDEN);
        let (_, event) = wait_for_sentiel_event(&sentiel).await;
        assert_eq!(event["data"]["verdict"], "blocked");
        assert_eq!(event["data"]["mode"], "enforce");
        server.abort();
    }

    #[tokio::test]
    async fn dlp_reports_when_a_published_change_cannot_be_audited() {
        let mut state = test_state("admin-secret");
        let path = unique_temp_path("miser_test_audit_directory", "test");
        std::fs::create_dir(&path).unwrap();
        state.audit = Arc::new(auth::AuditLog::new(path.clone()));
        let app = build_router(state);
        let (status, changed) = send(
            app.clone(),
            "PUT",
            "/admin/dlp/policies/review",
            Some("admin-secret"),
            Some(json!({"direction":"output"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(changed["audit_recorded"], false);
        let (_, current) = send(app, "GET", "/admin/dlp", Some("admin-secret"), None).await;
        assert_eq!(current["generation"], changed["generation"]);
        assert!(current["policies"]["review"].is_object());
        std::fs::remove_dir(path).unwrap();
    }

    #[tokio::test]
    async fn dlp_reloads_policies_from_config_file() {
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let config_path = unique_temp_path("miser_dlp_reload", "toml");
        std::fs::write(
            &config_path,
            r#"
[classifier]
mode = "heuristic"

[provider]
base_url = "http://localhost:9"
api_key = "test"

[tiers.trivial]
model = "test/model"

[dlp]
mode = "monitor"
default_policy = "standard"

[dlp.policies.standard]
direction = "input"
on_match = "redact"

[dlp.policies.standard.rules]
email = { action = "redact", severity = "medium" }
"#,
        )
        .expect("write reload config");
        let mut state = test_state_with("admin-secret", upstream.base_url.clone(), |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({
                    "standard": {
                        "direction": "input",
                        "on_match": "redact",
                        "rules": {"email": {"action": "block", "severity": "high"}}
                    }
                }),
            );
        });
        state.config_path = Some(config_path.clone());
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let email = concat!("alice", "@", "example.com");
        let prompt = format!("mail {email}");

        let (status, _headers, _bytes) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(user_prompt(&prompt)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, reloaded) = send(
            app.clone(),
            "POST",
            "/admin/dlp/reload",
            Some("admin-secret"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reloaded}");
        assert_eq!(reloaded["mode"], "monitor");

        let (status, headers, _) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(user_prompt(&prompt)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("tagged"));
        let requests = upstream.requests().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["messages"][0]["content"], prompt);
        let _ = std::fs::remove_file(&config_path);
    }

    #[tokio::test]
    async fn dlp_sentiel_receives_metadata_only_event() {
        let sentiel = spawn_mock_sentiel(StatusCode::OK).await;
        let sentiel_url = sentiel.url.clone();
        let upstream =
            spawn_mock_upstream(Duration::ZERO, StatusCode::OK, "application/json", None).await;
        let state = test_state_with("admin-secret", upstream.base_url.clone(), move |config| {
            config.dlp = dlp_config(
                "enforce",
                "standard",
                json!({
                    "standard": {
                        "direction": "input",
                        "on_match": "redact",
                        "rules": {"email": {"action": "redact", "severity": "medium"}}
                    }
                }),
            );
            config.dlp.sentiel = serde_json::from_value(json!({
                "enabled": true,
                "url": sentiel_url,
                "token_env": "SENTIEL_INGEST_TOKEN_UNSET_FOR_TEST",
                "token": "ingest-secret",
                "timeout_ms": 1000,
                "queue_capacity": 16
            }))
            .expect("sentiel config parses");
        });
        let app = build_router(state);
        let key = dlp_key(&app, "admin-secret", None).await;
        let email = concat!("alice", "@", "example.com");
        let (status, headers, _) = send_raw(
            app.clone(),
            "POST",
            "/v1/chat/completions",
            Some(&key),
            Some(user_prompt(&format!("mail {email}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_header(&headers, "x-miser-dlp"), Some("redacted"));
        let request_id = response_header(&headers, "x-miser-request-id")
            .expect("request id")
            .to_string();

        let (sentiel_headers, event) = wait_for_sentiel_event(&sentiel).await;
        assert_eq!(
            sentiel_headers
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer ingest-secret")
        );
        assert_eq!(event["source"], "miser");
        assert_eq!(event["event_type"], "llm_cost");
        assert_eq!(event["session_id"], request_id);
        assert_eq!(event["severity"], "medium");
        assert_eq!(event["data"]["kind"], "dlp_finding");
        assert_eq!(event["data"]["phase"], "input");
        assert_eq!(event["data"]["policy"], "standard");
        assert_eq!(event["data"]["verdict"], "redacted");
        assert_eq!(event["data"]["action"], "redact");
        assert_eq!(event["data"]["findings"][0]["rule"], "email");
        assert_eq!(event["data"]["findings"][0]["count"], 1);
        assert!(
            !event.to_string().contains(email),
            "raw value leaked: {event}"
        );
        assert!(!event.to_string().contains("[REDACTED"));
    }
}
