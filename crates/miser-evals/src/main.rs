use clap::{Parser, ValueEnum};
use miser_classifier::create_classifier;
use miser_types::{ChatCompletionRequest, ClassifierConfig, ClassifierMode, ComplexityTier};
use serde::Deserialize;
mod dlp;
mod dlp_entities;
mod quality;

use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader},
    num::NonZeroUsize,
};

#[derive(Parser, Debug)]
struct Args {
    #[arg(long, default_value = "evals/cases.jsonl")]
    corpus: String,
    #[arg(long, value_enum)]
    mode: Option<EvalMode>,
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
    /// USD per 1M input tokens for repricing classification at frontier rates.
    #[arg(long, default_value_t = 3.0)]
    frontier_price_in: f64,
    /// USD per 1M output tokens for repricing classification at frontier rates.
    #[arg(long, default_value_t = 15.0)]
    frontier_price_out: f64,
    #[arg(long, conflicts_with_all = ["dlp", "dlp_eval"])]
    quality: Option<String>,
    /// Run the offline DLP policy simulator instead of the classifier eval.
    #[arg(long, conflicts_with = "dlp_eval")]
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
    /// Evaluate Aadhaar enforcement on the pinned Obscura India synthetic JSONL.
    #[arg(long, conflicts_with_all = ["dlp", "dlp_eval", "dlp_entities_eval", "quality"])]
    dlp_aadhaar_heldout: Option<String>,
    /// Compare candidate-only and contextual DLP entity detection on a labelled span corpus.
    #[arg(long, conflicts_with_all = ["dlp", "dlp_eval", "quality"])]
    dlp_entities_eval: Option<String>,
    /// Emit ordered byte spans and this many warmed contextual scan timings per field, without text.
    #[arg(long, requires = "dlp_entities_eval")]
    dlp_entities_samples: Option<NonZeroUsize>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "snake_case")]
enum EvalMode {
    Heuristic,
    LocalLlm,
    CloudLlm,
    Jev,
    Hybrid,
}

impl From<EvalMode> for ClassifierMode {
    fn from(mode: EvalMode) -> Self {
        match mode {
            EvalMode::Heuristic => Self::Heuristic,
            EvalMode::LocalLlm => Self::LocalLlm,
            EvalMode::CloudLlm => Self::CloudLlm,
            EvalMode::Jev => Self::Jev,
            EvalMode::Hybrid => Self::Hybrid,
        }
    }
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
    if let Some(path) = args.dlp_aadhaar_heldout.as_deref() {
        return dlp::run_aadhaar_heldout(path);
    }
    if let Some(path) = args.dlp_entities_eval.as_deref() {
        return dlp_entities::run(path, args.dlp_entities_samples);
    }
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
    for (name, price) in [
        ("price-in", args.price_in),
        ("price-out", args.price_out),
        ("frontier-price-in", args.frontier_price_in),
        ("frontier-price-out", args.frontier_price_out),
    ] {
        anyhow::ensure!(
            price.is_finite() && price >= 0.0,
            "--{name} must be finite and nonnegative"
        );
    }
    let mode = args.mode.map(ClassifierMode::from);
    let mut config = match args.config.as_deref() {
        Some(path) => {
            let raw = std::fs::read_to_string(path)?;
            let gateway: miser_types::GatewayConfig = toml::from_str(&raw).map_err(|error| {
                anyhow::anyhow!("invalid gateway config {path}: {}", error.message())
            })?;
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
    let reader = BufReader::new(File::open(&args.corpus)?);
    let mut cases: Vec<Case> = Vec::new();
    for (index, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        cases.push(
            serde_json::from_str(&line)
                .map_err(|error| anyhow::anyhow!("{}:{}: {error}", args.corpus, index + 1))?,
        );
    }
    anyhow::ensure!(!cases.is_empty(), "classifier corpus contains no cases");
    let classifier = create_classifier(config)?;
    let mode_name = classifier.mode_name();
    let n = cases.len();
    let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(args.concurrency.clamp(1, n)));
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
    let mut outcomes: Vec<(ComplexityTier, ComplexityTier)> = Vec::with_capacity(n);
    let mut latency_ms: Vec<u64> = Vec::with_capacity(n);
    let mut fallbacks = 0usize;
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut matrix: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut escalated = 0usize;
    let mut cascaded = 0usize;
    for handle in handles {
        let (case, output) = handle.await??;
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
            "{} expected={:?} predicted={:?} confidence={} classifier={} latency_ms={}",
            case.id,
            case.expected_tier,
            output.tier,
            output.confidence,
            output.classifier,
            output.latency_ms,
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
    let (avg, p50, p95, p99, max) = latency_stats(&mut latency_ms);
    println!(
        "latency_ms_avg={avg:.1} latency_ms_p50={p50} latency_ms_p95={p95} latency_ms_p99={p99}"
    );
    println!(
        "escalation_rate={:.4} cascaded_rate={:.4} latency_p50_ms={p50} latency_p95_ms={p95} latency_mean_ms={avg:.1} latency_max_ms={max}",
        escalated as f64 / n as f64,
        cascaded as f64 / n as f64,
    );

    // Reprice the measured classifier token volume at frontier rates; this
    // does not estimate the cost of generating completions for these requests.
    if input_tokens > 0 || output_tokens > 0 {
        let cost = input_tokens as f64 / 1_000_000.0 * args.price_in
            + output_tokens as f64 / 1_000_000.0 * args.price_out;
        let per_1k = cost / n as f64 * 1000.0;
        println!(
            "tokens_in={input_tokens} tokens_out={output_tokens} classification_cost_usd={cost:.4} cost_per_1k_classifications_usd={per_1k:.4}"
        );
        let frontier = input_tokens as f64 / 1_000_000.0 * args.frontier_price_in
            + output_tokens as f64 / 1_000_000.0 * args.frontier_price_out;
        if frontier > 0.0 {
            println!(
                "classifier_cost_usd={:.8} frontier_cost_usd={:.8} cost_ratio={:.4}",
                cost,
                frontier,
                cost / frontier
            );
        }
    }

    println!("confusion={}", serde_json::to_string_pretty(&matrix)?);
    Ok(())
}

fn latency_stats(latency_ms: &mut [u64]) -> (f64, u64, u64, u64, u64) {
    latency_ms.sort_unstable();
    let n = latency_ms.len();
    let pct = |p: usize| latency_ms[(n * p).div_ceil(100) - 1];
    let avg = latency_ms.iter().sum::<u64>() as f64 / n as f64;
    (avg, pct(50), pct(95), pct(99), latency_ms[n - 1])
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
        assert_eq!(
            super::latency_stats(&mut [100, 10, 20, 30, 40, 50, 60, 70, 80, 90]),
            (55.0, 50, 100, 100, 100)
        );
    }
}
