use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Instant,
};

use axum::{extract::Request, http::HeaderValue, middleware::Next, response::Response};
use miser_classifier::JevMeter;
use miser_types::{ClassifierConfig, GatewayConfig};
use reqwest::StatusCode;
use serde_json::Value;

use crate::{
    AppState, accounting,
    auth::ApiKey,
    judge::{QualityJudge, Query},
    metrics, unix_now,
    usage::UsageRecord,
    validate,
};

// The typed answers are small; TypeSafe direct prices only input. Other
// backends may have a nonzero configured output rate.
const ESTIMATED_OUTPUT_TOKENS: u64 = 128;
const JUDGED: u8 = 1;
const DEGRADED: u8 = 2;
const PENDING: u8 = 4;

pub(super) fn configure(
    config: &GatewayConfig,
    env_key: Option<&str>,
) -> anyhow::Result<(ClassifierConfig, Option<QualityJudge>)> {
    let mut classifier = config.classifier.clone();
    let classifier_key = classifier
        .jev
        .api_key
        .take()
        .filter(|key| !key.trim().is_empty())
        .or_else(|| {
            env_key
                .filter(|key| !key.trim().is_empty())
                .map(str::to_owned)
        });
    if validate::uses_classifier_jev(&classifier) {
        if classifier.jev.enabled {
            check_credential(
                "classifier.jev",
                classifier_key.as_deref(),
                "classifier.jev.api_key or JEV_API_KEY",
            )?;
        } else {
            tracing::warn!(
                "classifier Jev is selected but classifier.jev.enabled is false; enable and configure the endpoint or disable Jev mode and the verification cascade"
            );
        }
    }
    classifier.jev.api_key = classifier_key;
    let quality = config
        .quality
        .judge
        .as_ref()
        .filter(|judge| judge.enabled)
        .map(|judge| {
            let key = judge
                .api_key
                .as_deref()
                .filter(|key| !key.trim().is_empty())
                .or(classifier.jev.api_key.as_deref());
            check_credential(
                "quality.judge",
                key,
                "quality.judge.api_key, classifier.jev.api_key or JEV_API_KEY",
            )?;
            Ok::<_, anyhow::Error>(QualityJudge::new(judge, key.unwrap_or_default().to_owned()))
        })
        .transpose()?;
    Ok((classifier, quality))
}

fn check_credential(prefix: &str, key: Option<&str>, sources: &str) -> anyhow::Result<()> {
    if let Some(key) = key {
        if !key.bytes().all(|byte| byte.is_ascii_graphic()) {
            anyhow::bail!(
                "{prefix} has an invalid bearer credential; check {sources} for whitespace or non-ASCII characters"
            );
        }
    } else {
        tracing::warn!(
            judge = prefix,
            "remote Jev unavailable: set {sources}; eligible requests will fall back with x-miser-judge: degraded"
        );
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct ResponseStatus(AtomicU8);

impl ResponseStatus {
    fn header(&self) -> HeaderValue {
        let flags = self.0.load(Ordering::Relaxed);
        HeaderValue::from_static(if flags & (DEGRADED | PENDING) != 0 {
            "degraded"
        } else if flags & JUDGED != 0 {
            "judged"
        } else {
            "not-run"
        })
    }

    fn finished(&self, success: bool) {
        self.0
            .fetch_or(if success { JUDGED } else { DEGRADED }, Ordering::Relaxed);
        self.0.fetch_and(!PENDING, Ordering::Relaxed);
    }
}

/// Outside authentication, extraction and timeout handling, so even their
/// early exits carry the same judge status as ordinary and streaming replies.
pub(super) async fn report(mut request: Request, next: Next) -> Response {
    if request.uri().path() != metrics::COMPLETIONS_ROUTE {
        return next.run(request).await;
    }
    let status = Arc::new(ResponseStatus::default());
    request.extensions_mut().insert(Arc::clone(&status));
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert("x-miser-judge", status.header());
    response
}

pub(super) struct RequestJudge<'a> {
    context: Context<'a>,
    classifier_attempt: Option<Attempt<'a>>,
}

#[derive(Clone, Copy)]
struct Context<'a> {
    state: &'a AppState,
    key: &'a ApiKey,
    requested_model: &'a str,
    request_id: &'a str,
    status: &'a ResponseStatus,
}

impl<'a> RequestJudge<'a> {
    pub(super) fn new(
        state: &'a AppState,
        key: &'a ApiKey,
        requested_model: &'a str,
        request_id: &'a str,
        status: &'a ResponseStatus,
    ) -> Self {
        Self {
            context: Context {
                state,
                key,
                requested_model,
                request_id,
                status,
            },
            classifier_attempt: None,
        }
    }

    pub(super) async fn evaluate<T>(
        &mut self,
        kind: &'static str,
        prepare: impl FnOnce(&crate::judge::QualityJudge) -> Option<Query<T>>,
    ) -> Option<T> {
        let context = self.context;
        let judge = context.state.quality_judge.as_ref()?;
        if !judge.has_key() {
            context.skip(kind, "missing_key");
            return None;
        }
        let Some(query) = prepare(judge) else {
            context.skip(kind, "input_limit");
            return None;
        };
        let attempt = context.reserve(kind, judge.model(), query.input_tokens_estimate())?;
        let reply = judge.send(query).await;
        let outcome = reply
            .result
            .as_ref()
            .err()
            .map_or("ok", |error| error.label());
        attempt.finish(outcome, reply.http_status, reply.body.as_ref());
        reply.result.ok()
    }
}

impl JevMeter for RequestJudge<'_> {
    fn skip(&mut self, kind: &'static str, reason: &'static str) {
        self.context.skip(kind, reason);
    }

    fn reserve(&mut self, kind: &'static str, input_tokens: u64) -> bool {
        let context = self.context;
        self.classifier_attempt = context.reserve(
            kind,
            &context.state.config.classifier.jev.model,
            input_tokens,
        );
        self.classifier_attempt.is_some()
    }

    fn finish(&mut self, outcome: &'static str, status: Option<StatusCode>, body: Option<&Value>) {
        self.classifier_attempt
            .take()
            .expect("admitted classifier attempt")
            .finish(outcome, status, body);
    }

    fn cancel(&mut self) {
        drop(self.classifier_attempt.take());
    }
}

impl<'a> Context<'a> {
    fn skip(self, kind: &'static str, outcome: &'static str) {
        self.status.finished(false);
        self.state
            .metrics
            .judge_skips_total
            .with_label_values(&[kind, outcome])
            .inc();
    }

    fn reserve(self, kind: &'static str, model: &'a str, input_tokens: u64) -> Option<Attempt<'a>> {
        let estimate = accounting::Estimate::for_model(
            &self.state.config,
            model,
            (input_tokens, ESTIMATED_OUTPUT_TOKENS),
        );
        let Some(amount) = estimate.projected_cost() else {
            self.skip(kind, "unpriced");
            return None;
        };
        let Some(window) =
            self.state
                .quotas
                .reserve_spend(&self.key.id, self.key.monthly_budget_usd, amount)
        else {
            self.skip(kind, "budget");
            return None;
        };
        self.status.0.fetch_or(PENDING, Ordering::Relaxed);
        Some(Attempt {
            context: self,
            model,
            kind,
            started: Instant::now(),
            estimate,
            amount,
            window,
            settled: false,
        })
    }
}

struct Attempt<'a> {
    context: Context<'a>,
    model: &'a str,
    kind: &'static str,
    started: Instant,
    estimate: accounting::Estimate,
    amount: f64,
    window: u32,
    settled: bool,
}

impl Attempt<'_> {
    fn record(&self, outcome: &'static str, status: u16, usage: accounting::Usage) {
        let context = self.context;
        context.status.finished(outcome == "ok");
        context
            .state
            .metrics
            .judge_calls_total
            .with_label_values(&[self.kind, outcome])
            .inc();
        if outcome != "ok" {
            let remedy = match status {
                401 | 403 => "verify the configured judge credential and its model access",
                404 => "verify the configured judge model, base_url and path",
                _ => "check the judge endpoint and judge call metrics",
            };
            tracing::warn!(
                request_id = context.request_id,
                judge_kind = self.kind,
                outcome,
                status,
                remedy,
                "remote judge did not return a verdict"
            );
        }
        context.state.usage.record(&UsageRecord {
            ts: unix_now(),
            key_id: context.key.id.clone(),
            client: context.key.client.clone(),
            model: self.model.to_owned(),
            requested_model: context.requested_model.to_owned(),
            tier: String::new(),
            prompt_tokens: usage.tokens.0,
            completion_tokens: usage.tokens.1,
            cost_usd: usage.cost_usd,
            latency_ms: self.started.elapsed().as_millis() as u64,
            cached: false,
            status,
            request_id: context.request_id.to_owned(),
            judge_call: true,
        });
    }

    fn finish(mut self, outcome: &'static str, status: Option<StatusCode>, body: Option<&Value>) {
        let rejected = status.is_some_and(|status| !status.is_success());
        let usage = self.estimate.read_evaluation(body, rejected);
        let context = self.context;
        context.state.quotas.adjust_spend(
            &context.key.id,
            usage.cost_usd - self.amount,
            self.window,
        );
        self.settled = true;
        self.record(outcome, status.map_or(502, |status| status.as_u16()), usage);
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.settled {
            // The remote service may finish after the client disconnects or
            // the gateway deadline expires. Report the retained reservation.
            self.record("cancelled", 499, self.estimate.estimated_usage());
        }
    }
}
