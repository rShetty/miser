use std::time::Instant;

use crate::{AppState, accounting, auth::ApiKey, judge::Query, unix_now, usage::UsageRecord};

// A fallback estimate for the small typed reply. TypeSafe direct prices only
// input; other backends may have a nonzero configured output rate.
const ESTIMATED_OUTPUT_TOKENS: u64 = 128;

pub(super) struct RequestJudge<'a> {
    state: &'a AppState,
    key: &'a ApiKey,
    requested_model: &'a str,
    request_id: &'a str,
    status: Option<&'static str>,
}

impl<'a> RequestJudge<'a> {
    pub(super) fn new(
        state: &'a AppState,
        key: &'a ApiKey,
        requested_model: &'a str,
        request_id: &'a str,
    ) -> Self {
        Self {
            state,
            key,
            requested_model,
            request_id,
            status: None,
        }
    }

    pub(super) fn header(&self) -> Option<&'static str> {
        self.status
    }

    fn skipped(&mut self, kind: &'static str, outcome: &'static str) {
        self.status = Some("degraded");
        self.state
            .metrics
            .judge_skips_total
            .with_label_values(&[kind, outcome])
            .inc();
    }

    pub(super) async fn evaluate<T>(
        &mut self,
        kind: &'static str,
        prepare: impl FnOnce(&crate::judge::QualityJudge) -> Option<Query<T>>,
    ) -> Option<T> {
        let state = self.state;
        let judge = state.quality_judge.as_ref()?;
        if !judge.has_key() {
            self.skipped(kind, "missing_key");
            return None;
        }
        let Some(query) = prepare(judge) else {
            self.skipped(kind, "input_limit");
            return None;
        };
        let model = judge.model();
        let estimate = accounting::Estimate::for_model(
            &state.config,
            model,
            (query.input_tokens_estimate(), ESTIMATED_OUTPUT_TOKENS),
        );
        let Some(amount) = estimate.projected_cost() else {
            self.skipped(kind, "unpriced");
            return None;
        };
        let Some(window) =
            state
                .quotas
                .reserve_spend(&self.key.id, self.key.monthly_budget_usd, amount)
        else {
            self.skipped(kind, "budget");
            return None;
        };
        let attempt = Attempt {
            context: self,
            model,
            kind,
            started: Instant::now(),
            pending_usage: Some(estimate.estimated_usage()),
        };
        let reply = judge.send(query).await;
        let outcome = reply
            .result
            .as_ref()
            .err()
            .map_or("ok", |error| error.label());
        let usage = if reply.http_status.is_some_and(|status| !status.is_success()) {
            // Explicit provider rejections are not billed by TypeSafe. For
            // uncertain delivery or an unreadable success, keep the estimate.
            accounting::Usage::default()
        } else {
            estimate.read_evaluation(reply.body.as_ref())
        };
        state
            .quotas
            .adjust_spend(&attempt.context.key.id, usage.cost_usd - amount, window);
        let status = reply.http_status.map_or(502, |status| status.as_u16());
        attempt.finish(outcome, status, usage);
        let result = reply.result.ok();
        if result.is_none() {
            self.status = Some("degraded");
        } else if self.status.is_none() {
            self.status = Some("judged");
        }
        result
    }
}

struct Attempt<'a, 'request> {
    context: &'a RequestJudge<'request>,
    model: &'a str,
    kind: &'static str,
    started: Instant,
    pending_usage: Option<accounting::Usage>,
}

impl Attempt<'_, '_> {
    fn record(&self, outcome: &'static str, status: u16, usage: accounting::Usage) {
        let context = self.context;
        context
            .state
            .metrics
            .judge_calls_total
            .with_label_values(&[self.kind, outcome])
            .inc();
        if outcome != "ok" {
            tracing::warn!(
                request_id = context.request_id,
                judge_kind = self.kind,
                outcome,
                status,
                "quality judge did not return a verdict"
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

    fn finish(mut self, outcome: &'static str, status: u16, usage: accounting::Usage) {
        self.pending_usage = None;
        self.record(outcome, status, usage);
    }
}

impl Drop for Attempt<'_, '_> {
    fn drop(&mut self) {
        if let Some(usage) = self.pending_usage.take() {
            // The remote service may finish after the client disconnects or
            // the gateway deadline expires. Report the retained reservation.
            self.record("cancelled", 499, usage);
        }
    }
}
