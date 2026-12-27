//! Prometheus metrics exposed at `/metrics`.
//!
//! All counters live in a private [`Registry`] so the gateway never
//! collides with collectors registered by other libraries in the same
//! process. Rendering uses the standard text exposition format.

use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, Opts, Registry, TextEncoder,
};

/// Route label recorded for the chat completions endpoint.
pub const COMPLETIONS_ROUTE: &str = "/v1/chat/completions";

/// Set of registered gateway metrics shared through `AppState`.
#[derive(Clone)]
pub struct Metrics {
    registry: Registry,
    /// Total requests by route and response status code.
    pub requests_total: IntCounterVec,
    /// Request latency in seconds by route.
    pub request_duration_seconds: HistogramVec,
    /// Requests served per effective classification tier.
    pub tier_requests_total: IntCounterVec,
    /// Exact-match response cache hits.
    pub cache_hits_total: IntCounter,
    /// Semantic cache hits whose prompts passed equivalence validation.
    pub semantic_hits_total: IntCounter,
    /// Response cache misses.
    pub cache_misses_total: IntCounter,
    /// Responses the Jev quality gate rejected, which were then retried one
    /// tier up. Counts only real gate escalations, so it measures the judge.
    pub quality_escalations_total: IntCounter,
    pub judge_calls_total: IntCounterVec,
    pub judge_skips_total: IntCounterVec,
    /// Requests whose tier was raised above the classifier's tier by a
    /// pre-flight floor (tools, low confidence, structured output, agentic
    /// task, tool history). No quality check runs for these, so they are
    /// deliberately kept out of `quality_escalations_total`.
    pub tier_floors_total: IntCounter,
    /// Failed or errored upstream provider responses.
    pub upstream_errors_total: IntCounter,
    /// Total DLP findings (one per matched rule/field pair).
    pub dlp_findings_total: IntCounter,
    /// Requests or responses blocked by a DLP policy.
    pub dlp_blocked_total: IntCounter,
    /// Requests or responses redacted by a DLP policy.
    pub dlp_redactions_total: IntCounter,
    /// Findings by rule, policy, direction, and action (bounded by config).
    pub dlp_findings_labeled_total: IntCounterVec,
    /// Shadow findings by rule, policy and direction; they never enforce.
    pub dlp_shadow_findings_total: IntCounterVec,
    /// Completed local NLP batches and unavailable or rejected replies.
    pub dlp_nlp_batches_total: IntCounterVec,
    pub dlp_scan_unavailable_total: IntCounterVec,
    /// Large input queue admission and scan outcomes.
    pub dlp_overflow_total: IntCounterVec,
    /// Blocked scans by policy, direction, and action.
    pub dlp_blocked_labeled_total: IntCounterVec,
    /// Redacted scans by policy, direction, and action.
    pub dlp_redactions_labeled_total: IntCounterVec,
    /// DLP finding events successfully delivered to Sentiel.
    pub dlp_events_sent_total: IntCounter,
    /// DLP finding events Sentiel rejected or could not be sent to.
    pub dlp_events_failed_total: IntCounter,
    /// DLP finding events dropped because the Sentiel queue was full.
    pub dlp_events_dropped_total: IntCounter,
    /// Successful hot reloads of DLP policy configuration.
    pub dlp_policy_reloads_total: IntCounter,
    /// Times a catalog tier's active model was swapped for the next
    /// candidate after repeated upstream failures.
    pub catalog_failovers_total: IntCounter,
}

impl Metrics {
    /// Creates and registers every gateway metric.
    pub fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let requests_total = IntCounterVec::new(
            Opts::new(
                "miser_requests_total",
                "Total requests by route and HTTP status code.",
            ),
            &["route", "status"],
        )?;
        let request_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "miser_request_duration_seconds",
                "Request latency in seconds by route.",
            ),
            &["route"],
        )?;
        let tier_requests_total = IntCounterVec::new(
            Opts::new(
                "miser_tier_requests_total",
                "Requests served per effective classification tier.",
            ),
            &["tier"],
        )?;
        let cache_hits_total =
            IntCounter::new("miser_cache_hits_total", "Exact-match response cache hits.")?;
        let cache_misses_total = IntCounter::new("miser_cache_misses_total", "Cache misses.")?;
        let semantic_hits_total = IntCounter::new(
            "miser_semantic_hits_total",
            "Semantic cache hits whose prompts passed equivalence validation.",
        )?;
        let quality_escalations_total = IntCounter::new(
            "miser_quality_escalations_total",
            "Responses the Jev quality gate rejected, which were then retried one tier up.",
        )?;
        let judge_calls_total = IntCounterVec::new(
            Opts::new(
                "miser_judge_calls_total",
                "Remote Jev evaluations (classification, verification, quality and equivalence) by purpose and outcome.",
            ),
            &["kind", "outcome"],
        )?;
        let judge_skips_total = IntCounterVec::new(
            Opts::new(
                "miser_judge_skips_total",
                "Skipped Jev evaluations by purpose and reason.",
            ),
            &["kind", "outcome"],
        )?;
        let tier_floors_total = IntCounter::new(
            "miser_tier_floors_total",
            "Requests whose tier was raised above the classifier's tier by a pre-flight floor (tools, low confidence, structured output, agentic task, tool history).",
        )?;
        let upstream_errors_total = IntCounter::new(
            "miser_upstream_errors_total",
            "Failed or errored upstream provider responses.",
        )?;
        let dlp_findings_total = IntCounter::new(
            "miser_dlp_findings_total",
            "Total DLP findings (rule/field matches).",
        )?;
        let dlp_blocked_total = IntCounter::new(
            "miser_dlp_blocked_total",
            "Requests or responses blocked by a DLP policy.",
        )?;
        let dlp_redactions_total = IntCounter::new(
            "miser_dlp_redactions_total",
            "Requests or responses redacted by a DLP policy.",
        )?;
        let dlp_findings_labeled_total = IntCounterVec::new(
            Opts::new(
                "miser_dlp_findings_labeled_total",
                "DLP findings by rule, policy, direction, and action.",
            ),
            &["rule", "policy", "direction", "action"],
        )?;
        let dlp_shadow_findings_total = IntCounterVec::new(
            Opts::new(
                "miser_dlp_shadow_findings_total",
                "Observed DLP shadow findings.",
            ),
            &["rule", "policy", "direction"],
        )?;
        let dlp_nlp_batches_total = IntCounterVec::new(
            Opts::new(
                "miser_dlp_nlp_batches_total",
                "Local DLP NLP batches by direction and result.",
            ),
            &["direction", "result"],
        )?;
        let dlp_blocked_labeled_total = IntCounterVec::new(
            Opts::new(
                "miser_dlp_blocked_labeled_total",
                "Blocked DLP scans by policy, direction, and action.",
            ),
            &["policy", "direction", "action"],
        )?;
        let dlp_redactions_labeled_total = IntCounterVec::new(
            Opts::new(
                "miser_dlp_redactions_labeled_total",
                "Redacted DLP scans by policy, direction, and action.",
            ),
            &["policy", "direction", "action"],
        )?;
        let dlp_events_sent_total = IntCounter::new(
            "miser_dlp_events_sent_total",
            "DLP finding events delivered to Sentiel.",
        )?;
        let dlp_events_failed_total = IntCounter::new(
            "miser_dlp_events_failed_total",
            "DLP finding events Sentiel rejected or could not be sent to.",
        )?;
        let dlp_events_dropped_total = IntCounter::new(
            "miser_dlp_events_dropped_total",
            "DLP finding events dropped before they could be delivered or retained.",
        )?;
        let dlp_policy_reloads_total = IntCounter::new(
            "miser_dlp_policy_reloads_total",
            "Successful hot reloads of DLP policy configuration.",
        )?;
        let catalog_failovers_total = IntCounter::new(
            "miser_catalog_failovers_total",
            "Catalog tier active models swapped to the next candidate after repeated upstream failures.",
        )?;

        registry.register(Box::new(requests_total.clone()))?;
        registry.register(Box::new(request_duration_seconds.clone()))?;
        registry.register(Box::new(tier_requests_total.clone()))?;
        registry.register(Box::new(cache_hits_total.clone()))?;
        registry.register(Box::new(cache_misses_total.clone()))?;
        registry.register(Box::new(semantic_hits_total.clone()))?;
        registry.register(Box::new(quality_escalations_total.clone()))?;
        registry.register(Box::new(judge_calls_total.clone()))?;
        registry.register(Box::new(judge_skips_total.clone()))?;
        registry.register(Box::new(tier_floors_total.clone()))?;
        registry.register(Box::new(upstream_errors_total.clone()))?;
        registry.register(Box::new(dlp_findings_total.clone()))?;
        registry.register(Box::new(dlp_blocked_total.clone()))?;
        registry.register(Box::new(dlp_redactions_total.clone()))?;
        registry.register(Box::new(dlp_findings_labeled_total.clone()))?;
        registry.register(Box::new(dlp_shadow_findings_total.clone()))?;
        registry.register(Box::new(dlp_nlp_batches_total.clone()))?;
        let dlp_scan_unavailable_total = IntCounterVec::new(
            Opts::new(
                "miser_dlp_scan_unavailable_total",
                "DLP work shed or cancelled by the gateway worker pool.",
            ),
            &["reason"],
        )?;
        registry.register(Box::new(dlp_scan_unavailable_total.clone()))?;
        let dlp_overflow_total = IntCounterVec::new(
            Opts::new(
                "miser_dlp_overflow_total",
                "Large DLP input queue and scan outcomes.",
            ),
            &["result"],
        )?;
        registry.register(Box::new(dlp_overflow_total.clone()))?;
        registry.register(Box::new(dlp_blocked_labeled_total.clone()))?;
        registry.register(Box::new(dlp_redactions_labeled_total.clone()))?;
        registry.register(Box::new(dlp_events_sent_total.clone()))?;
        registry.register(Box::new(dlp_events_failed_total.clone()))?;
        registry.register(Box::new(dlp_events_dropped_total.clone()))?;
        registry.register(Box::new(dlp_policy_reloads_total.clone()))?;
        registry.register(Box::new(catalog_failovers_total.clone()))?;

        Ok(Self {
            registry,
            requests_total,
            request_duration_seconds,
            tier_requests_total,
            cache_hits_total,
            cache_misses_total,
            semantic_hits_total,
            quality_escalations_total,
            judge_calls_total,
            judge_skips_total,
            tier_floors_total,
            upstream_errors_total,
            catalog_failovers_total,
            dlp_findings_total,
            dlp_blocked_total,
            dlp_redactions_total,
            dlp_findings_labeled_total,
            dlp_shadow_findings_total,
            dlp_nlp_batches_total,
            dlp_scan_unavailable_total,
            dlp_overflow_total,
            dlp_blocked_labeled_total,
            dlp_redactions_labeled_total,
            dlp_events_sent_total,
            dlp_events_failed_total,
            dlp_events_dropped_total,
            dlp_policy_reloads_total,
        })
    }

    /// Renders every metric in the Prometheus text exposition format.
    pub fn render(&self) -> Result<String, prometheus::Error> {
        let encoder = TextEncoder::new();
        let mut buffer = Vec::new();
        encoder.encode(&self.registry.gather(), &mut buffer)?;
        Ok(String::from_utf8_lossy(&buffer).into_owned())
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new().expect("gateway metrics must register")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_exposes_all_metric_families() {
        let metrics = Metrics::new().unwrap();
        // Vector families only appear in the exposition once they have at
        // least one child series, so touch every family before rendering.
        metrics
            .requests_total
            .with_label_values(&[COMPLETIONS_ROUTE, "200"])
            .inc();
        metrics
            .request_duration_seconds
            .with_label_values(&[COMPLETIONS_ROUTE])
            .observe(0.01);
        metrics
            .tier_requests_total
            .with_label_values(&["trivial"])
            .inc();
        let text = metrics.render().unwrap();
        for family in [
            "# HELP miser_requests_total",
            "# HELP miser_request_duration_seconds",
            "# HELP miser_tier_requests_total",
            "# HELP miser_cache_hits_total",
            "# HELP miser_cache_misses_total",
            "# HELP miser_quality_escalations_total",
            "# HELP miser_upstream_errors_total",
        ] {
            assert!(text.contains(family), "missing {family} in:\n{text}");
        }
    }

    #[test]
    fn counters_increment_and_render_with_labels() {
        let metrics = Metrics::new().unwrap();
        metrics
            .requests_total
            .with_label_values(&[COMPLETIONS_ROUTE, "200"])
            .inc();
        metrics.cache_hits_total.inc();
        metrics.cache_misses_total.inc();
        metrics.cache_misses_total.inc();
        metrics
            .tier_requests_total
            .with_label_values(&["hard"])
            .inc();
        metrics.quality_escalations_total.inc();
        metrics.upstream_errors_total.inc();
        metrics
            .request_duration_seconds
            .with_label_values(&[COMPLETIONS_ROUTE])
            .observe(0.25);

        let text = metrics.render().unwrap();
        assert!(
            text.contains(concat!(
                "miser_requests_total{route=\"/v1/chat/completions\",",
                "status=\"200\"} 1"
            )),
            "request counter missing in:\n{text}"
        );
        assert!(text.contains("miser_cache_hits_total 1"), "{text}");
        assert!(text.contains("miser_cache_misses_total 2"), "{text}");
        assert!(
            text.contains("miser_tier_requests_total{tier=\"hard\"} 1"),
            "{text}"
        );
        assert!(text.contains("miser_quality_escalations_total 1"), "{text}");
        assert!(text.contains("miser_upstream_errors_total 1"), "{text}");
        assert!(
            text.contains(concat!(
                "miser_request_duration_seconds_bucket{route=\"/v1/chat/completions\",",
                "le=\"0.25\"} 1"
            )),
            "histogram bucket missing in:\n{text}"
        );
    }

    #[test]
    fn semantic_and_failover_counters_render() {
        let metrics = Metrics::new().unwrap();
        metrics.semantic_hits_total.inc();
        metrics.semantic_hits_total.inc();
        metrics.catalog_failovers_total.inc();
        let text = metrics.render().unwrap();
        assert!(text.contains("# HELP miser_semantic_hits_total"), "{text}");
        assert!(text.contains("miser_semantic_hits_total 2"), "{text}");
        assert!(
            text.contains("# HELP miser_catalog_failovers_total"),
            "{text}"
        );
        assert!(text.contains("miser_catalog_failovers_total 1"), "{text}");
    }

    #[test]
    fn tier_floor_counter_is_distinct_from_quality_escalations() {
        // A pre-flight floor (tools, low confidence, structured output,
        // agentic task, tool history) raises the tier without any quality
        // check running. Counting those as quality escalations made
        // `miser_quality_escalations_total` meaningless for the Jev gate:
        // agentic traffic floors to Hard by construction, so nearly every
        // request incremented it while the judge never graded anything.
        let metrics = Metrics::new().unwrap();
        metrics.tier_floors_total.inc();
        metrics.tier_floors_total.inc();
        metrics.tier_floors_total.inc();
        let text = metrics.render().unwrap();
        assert!(text.contains("# HELP miser_tier_floors_total"), "{text}");
        assert!(text.contains("miser_tier_floors_total 3"), "{text}");
        assert!(
            text.contains("miser_quality_escalations_total 0"),
            "floors must not touch the quality counter:\n{text}"
        );
    }

    #[test]
    fn status_labels_render_as_distinct_series() {
        let metrics = Metrics::new().unwrap();
        metrics
            .requests_total
            .with_label_values(&[COMPLETIONS_ROUTE, "200"])
            .inc();
        metrics
            .requests_total
            .with_label_values(&[COMPLETIONS_ROUTE, "200"])
            .inc();
        metrics
            .requests_total
            .with_label_values(&[COMPLETIONS_ROUTE, "502"])
            .inc();
        let text = metrics.render().unwrap();
        assert!(
            text.contains(concat!(
                "miser_requests_total{route=\"/v1/chat/completions\",",
                "status=\"200\"} 2"
            )),
            "same-label children must accumulate:\n{text}"
        );
        assert!(
            text.contains(concat!(
                "miser_requests_total{route=\"/v1/chat/completions\",",
                "status=\"502\"} 1"
            )),
            "different status must be its own series:\n{text}"
        );
    }

    #[test]
    fn histogram_buckets_are_cumulative_and_count_and_sum_render() {
        let metrics = Metrics::new().unwrap();
        metrics
            .request_duration_seconds
            .with_label_values(&[COMPLETIONS_ROUTE])
            .observe(0.05);
        metrics
            .request_duration_seconds
            .with_label_values(&[COMPLETIONS_ROUTE])
            .observe(0.3);
        let text = metrics.render().unwrap();
        assert!(
            text.contains(concat!(
                "miser_request_duration_seconds_bucket{route=\"/v1/chat/completions\",",
                "le=\"0.1\"} 1"
            )),
            "only the faster request falls under le=0.1:\n{text}"
        );
        assert!(
            text.contains(concat!(
                "miser_request_duration_seconds_bucket{route=\"/v1/chat/completions\",",
                "le=\"0.5\"} 2"
            )),
            "cumulative bucket includes both observations:\n{text}"
        );
        assert!(
            text.contains(concat!(
                "miser_request_duration_seconds_count{route=\"/v1/chat/completions\"}",
                " 2"
            )),
            "{text}"
        );
        assert!(
            text.contains("miser_request_duration_seconds_sum{route=\"/v1/chat/completions\"}"),
            "sum series must render:\n{text}"
        );
    }
}
