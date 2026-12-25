use clap::Parser;
use miser_classifier::Classifier;
use miser_types::{ChatCompletionRequest, ClassifierConfig, ClassifierMode, ComplexityTier};
use serde::Deserialize;
mod dlp;
mod quality;

use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader},
};

#[derive(Parser, Debug)]
struct Args {
    #[arg(long, default_value = "evals/cases.jsonl")]
    corpus: String,
    #[arg(long)]
    mode: Option<String>,
    /// TOML gateway config supplying classifier endpoint settings
    /// (defaults to built-in empty config; heuristic-only runs need none).
    #[arg(long)]
    config: Option<String>,
    /// Parallel in-flight classifications. Results print in corpus order;
    /// latency is measured per classification and excludes semaphore wait.
    #[arg(long, default_value_t = 1)]
    concurrency: usize,
    /// USD per 1M input tokens for the classifier model (Jev default 0.04).
    #[arg(long, default_value_t = default_price_in())]
    price_in: f64,
    /// USD per 1M output tokens for the classifier model (Jev default 0.16).
    #[arg(long, default_value_t = default_price_out())]
    price_out: f64,
    /// USD per 1M input tokens for the strongest model, used only for the
    /// counterfactual "what if everything went to the top tier" baseline.
    #[arg(long, default_value_t = 3.0)]
    frontier_price_in: f64,
    /// USD per 1M output tokens for the strongest model (baseline only).
    #[arg(long, default_value_t = 15.0)]
    frontier_price_out: f64,
    #[arg(long)]
    quality: Option<String>,
    /// Run the offline DLP policy simulator instead of the classifier eval.
    #[arg(long)]
    dlp: bool,
    /// Policy name to simulate (default: standard).
    #[arg(long, default_value = "standard")]
    dlp_policy: String,
    /// Policy direction to simulate: input or output.
    #[arg(long, default_value = "input")]
    dlp_direction: String,
    /// Text to inspect. When omitted, read stdin.
    #[arg(long)]
    dlp_text: Option<String>,
    /// Override the configured DLP mode for this dry run: off | monitor | enforce.
    #[arg(long)]
    dlp_mode: Option<String>,
    /// Run a labelled DLP detector corpus and report precision/recall per detector.
    #[arg(long)]
    dlp_eval: Option<String>,
}

fn default_price_in() -> f64 {
    std::env::var("MISER_PRICE_IN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.04)
}

fn default_price_out() -> f64 {
    std::env::var("MISER_PRICE_OUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.16)
}

#[derive(Debug, Deserialize)]
struct Case {
    id: String,
    expected_tier: ComplexityTier,
    request: ChatCompletionRequest,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if let Some(path) = args.dlp_eval.as_deref() {
        return dlp::run_eval(path);
    }
    if args.dlp {
        let text = match args.dlp_text.as_deref() {
            Some(text) => text.to_string(),
            None => {
                use std::io::Read as _;
                let mut buffer = String::new();
                std::io::stdin().read_to_string(&mut buffer)?;
                buffer
            }
        };
        let config_path = args.config.as_deref().unwrap_or("config/miser.toml");
        return dlp::run(
            config_path,
            &args.dlp_policy,
            &args.dlp_direction,
            args.dlp_mode.as_deref(),
            &text,
        );
    }
    if let Some(path) = args.quality.as_deref() {
        return quality::run(path);
    }
    let mode = args.mode.as_deref().map(|mode| match mode {
        "heuristic" => ClassifierMode::Heuristic,
        "local_llm" => ClassifierMode::LocalLlm,
        "cloud_llm" => ClassifierMode::CloudLlm,
        "jev" => ClassifierMode::Jev,
        _ => ClassifierMode::Hybrid,
    });
    let mut config = match args.config.as_deref() {
        Some(path) => {
            let raw = std::fs::read_to_string(path)?;
            let gateway: miser_types::GatewayConfig = toml::from_str(&raw)?;
            gateway.classifier
        }
        None => {
            let mut config: ClassifierConfig = serde_json::from_str("{}").unwrap();
            // Bare runs (no --config) have no endpoint settings; executing the
            // default jev mode there would just report all-fallback failures.
            if mode.is_none() {
                config.mode = ClassifierMode::Heuristic;
            }
            config
        }
    };
    if let Some(mode) = mode {
        config.mode = mode;
    }
    // Endpoint API keys come from the environment when not set in config.
    if config.jev.api_key.as_deref().unwrap_or_default().is_empty() {
        if let Ok(key) = std::env::var("JEV_API_KEY") {
            if !key.is_empty() {
                config.jev.api_key = Some(key);
            }
        }
    }
    if config
        .cloud_llm
        .api_key
        .as_deref()
        .unwrap_or_default()
        .is_empty()
    {
        if let Ok(key) = std::env::var("OPENROUTER_API_KEY") {
            if !key.is_empty() {
                config.cloud_llm.api_key = Some(key);
            }
        }
    }
    let classifier = Classifier::new(config)?;
    let classifier = std::sync::Arc::new(classifier);
    let mode_name = classifier.mode_name();
    let reader = BufReader::new(File::open(&args.corpus)?);
    let mut cases: Vec<Case> = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        cases.push(serde_json::from_str(&line)?);
    }
    let concurrency = args.concurrency.max(1);
    let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(concurrency));
    let mut handles = Vec::with_capacity(cases.len());
    for case in cases {
        let classifier = classifier.clone();
        let permit = permits.clone().acquire_owned().await?;
        handles.push(tokio::spawn(async move {
            let output = classifier.classify(&case.request).await;
            drop(permit);
            output.map(|output| (case, output))
        }));
    }
    let mut indexed: Vec<Option<(Case, miser_types::ClassificationResult)>> =
        Vec::with_capacity(handles.len());
    for handle in handles {
        indexed.push(Some(handle.await??));
    }
    let mut outcomes: Vec<(ComplexityTier, ComplexityTier)> = Vec::with_capacity(indexed.len());
    let mut latency_ms: Vec<u64> = Vec::new();
    let mut fallbacks = 0usize;
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut matrix: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut escalated = 0usize;
    let mut cascaded = 0usize;
    for slot in indexed.iter_mut() {
        let (case, output) = slot.take().expect("all results collected");
        latency_ms.push(output.latency_ms);
        // Escalation is the cost side of the trade-off. Accuracy on its own
        // cannot distinguish a well-tuned router from one that sends everything
        // to the strongest model, so the rate is reported next to it.
        if matches!(
            output.tier,
            ComplexityTier::Hard | ComplexityTier::Reasoning
        ) {
            escalated += 1;
        }
        if output.cascade.is_some() {
            cascaded += 1;
        }
        if mode_name != "heuristic" && mode_name != "hybrid" && output.classifier == "heuristic" {
            fallbacks += 1;
        }
        if let Some(usage) = output.extra.get("usage") {
            // TypeSafe returns input_tokens/output_tokens; OpenAI-style
            // payloads use prompt_tokens/completion_tokens.
            input_tokens += usage
                .get("input_tokens")
                .or_else(|| usage.get("prompt_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            output_tokens += usage
                .get("output_tokens")
                .or_else(|| usage.get("completion_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        }
        *matrix
            .entry(format!("{:?}", case.expected_tier))
            .or_default()
            .entry(format!("{:?}", output.tier))
            .or_default() += 1;
        println!(
            "{} expected={:?} predicted={:?} confidence={:.2} classifier={}",
            case.id, case.expected_tier, output.tier, output.confidence, output.classifier
        );
        outcomes.push((case.expected_tier, output.tier));
    }
    let metrics = Metrics::from_outcomes(&outcomes);
    println!(
        "exact_accuracy={:.4} adjacent_accuracy={:.4} under_routing={:.4} over_routing={:.4} mean_tier_distance={:.4} cases={total_cases} failures={fallbacks}",
        metrics.exact,
        metrics.adjacent,
        metrics.under_routing,
        metrics.over_routing,
        metrics.mean_distance,
        total_cases = metrics.total,
        fallbacks = fallbacks,
    );
    if !latency_ms.is_empty() {
        let (avg, p50, p95, p99) = latency_stats(&latency_ms);
        println!(
            "latency_ms_avg={avg:.1} latency_ms_p50={p50} latency_ms_p95={p95} latency_ms_p99={p99}"
        );
    }
    if input_tokens > 0 || output_tokens > 0 {
        let cost =
            input_tokens as f64 / 1e6 * args.price_in + output_tokens as f64 / 1e6 * args.price_out;
        let per_1k = if metrics.total > 0 {
            cost / metrics.total as f64 * 1000.0
        } else {
            0.0
        };
        println!(
            "tokens_in={input_tokens} tokens_out={output_tokens} classification_cost_usd={cost:.4} cost_per_1k_classifications_usd={per_1k:.4}"
        );
    }
    // Latency percentiles. p95 rather than the mean: routing latency is
    // tail-dominated, and a mean hides the requests that actually stall a user.
    let mut sorted = latency_ms.clone();
    sorted.sort_unstable();
    let pct = |p: usize| -> u64 {
        if sorted.is_empty() {
            return 0;
        }
        let idx = (sorted.len() - 1) * p / 100;
        sorted[idx]
    };
    let n = indexed.len().max(1);
    let mean_latency: u64 = if sorted.is_empty() {
        0
    } else {
        sorted.iter().sum::<u64>() / sorted.len() as u64
    };
    println!(
        "escalation_rate={:.4} cascaded_rate={:.4} latency_p50_ms={} latency_p95_ms={} latency_mean_ms={} latency_max_ms={}",
        escalated as f64 / n as f64,
        cascaded as f64 / n as f64,
        pct(50),
        pct(95),
        mean_latency,
        sorted.last().copied().unwrap_or(0),
    );

    // Counterfactual: what the same traffic would have cost had every request
    // been sent to the strongest model. A *counterfactual estimate*, not an
    // invoice -- it ignores tokenisation differences, caching and streaming.
    if input_tokens > 0 || output_tokens > 0 {
        let routed = input_tokens as f64 / 1_000_000.0 * args.price_in
            + output_tokens as f64 / 1_000_000.0 * args.price_out;
        let top_tier = args.frontier_price_in.max(args.price_in);
        let top_tier_out = args.frontier_price_out.max(args.price_out);
        let frontier = input_tokens as f64 / 1_000_000.0 * top_tier
            + output_tokens as f64 / 1_000_000.0 * top_tier_out;
        if frontier > 0.0 {
            println!(
                "classifier_cost_usd={:.8} frontier_cost_usd={:.8} cost_ratio={:.4}",
                routed,
                frontier,
                routed / frontier
            );
        }
    }

    println!("confusion={}", serde_json::to_string_pretty(&matrix)?);
    Ok(())
}

fn latency_stats(latency_ms: &[u64]) -> (f64, u64, u64, u64) {
    let mut sorted = latency_ms.to_vec();
    sorted.sort_unstable();
    let pct = |rank: usize| sorted[rank.min(sorted.len() - 1)];
    let avg = sorted.iter().sum::<u64>() as f64 / sorted.len() as f64;
    (
        avg,
        pct(sorted.len() / 2),
        pct(sorted.len() * 95 / 100),
        pct(sorted.len() * 99 / 100),
    )
}

/// Ordinal tier metrics over (expected, predicted) pairs.
#[derive(Debug, Default)]
struct Metrics {
    total: usize,
    exact: f64,
    adjacent: f64,
    under_routing: f64,
    over_routing: f64,
    mean_distance: f64,
}

impl Metrics {
    fn from_outcomes(outcomes: &[(ComplexityTier, ComplexityTier)]) -> Self {
        if outcomes.is_empty() {
            return Self::default();
        }
        let mut exact = 0usize;
        let mut adjacent = 0usize;
        let mut under = 0usize;
        let mut over = 0usize;
        let mut distance = 0i64;
        for &(expected, predicted) in outcomes {
            let d = predicted as i32 - expected as i32;
            distance += (d as i64).abs();
            if d == 0 {
                exact += 1;
                adjacent += 1;
            } else {
                if d < 0 {
                    under += 1;
                } else {
                    over += 1;
                }
                if d.abs() <= 1 {
                    adjacent += 1;
                }
            }
        }
        let n = outcomes.len() as f64;
        Self {
            total: outcomes.len(),
            exact: exact as f64 / n,
            adjacent: adjacent as f64 / n,
            under_routing: under as f64 / n,
            over_routing: over as f64 / n,
            mean_distance: distance as f64 / n,
        }
    }
}

#[cfg(test)]
mod metrics_tests {
    use super::Metrics;
    use miser_types::ComplexityTier::*;

    #[test]
    fn perfect_classification() {
        let m = Metrics::from_outcomes(&[(Trivial, Trivial), (Hard, Hard)]);
        assert_eq!(
            (
                m.exact,
                m.adjacent,
                m.under_routing,
                m.over_routing,
                m.mean_distance
            ),
            (1.0, 1.0, 0.0, 0.0, 0.0)
        );
    }

    #[test]
    fn under_and_over_routing_split() {
        let m =
            Metrics::from_outcomes(&[(Standard, Trivial), (Standard, Reasoning), (Simple, Simple)]);
        assert_eq!(m.exact, 1.0 / 3.0);
        assert_eq!(m.adjacent, 1.0 / 3.0);
        assert_eq!(m.under_routing, 1.0 / 3.0);
        assert_eq!(m.over_routing, 1.0 / 3.0);
        assert!((m.mean_distance - 4.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn empty_corpus_is_zeroed() {
        let m = Metrics::from_outcomes(&[]);
        assert_eq!(m.total, 0);
        assert_eq!(m.exact, 0.0);
    }

    #[test]
    fn latency_percentiles() {
        let stats = super::latency_stats(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 100]);
        assert_eq!(stats.0, 55.0);
        assert_eq!(stats.1, 60);
        assert_eq!(stats.2, 100);
        assert_eq!(stats.3, 100);
    }
}
