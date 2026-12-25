# Benchmarks and routing accuracy

These are historical measurements, not performance guarantees for the shipped
model table. See [Evaluation Methodology](./EVALUATION.md) for corpus and metric
definitions and [Quality](./QUALITY.md) for completion and software-engineering
runs. Record model IDs, rubric, configuration, and deployment when comparing a
new run against these results.

## Held-out classifier benchmark

One run on `evals/classifier_cases.jsonl` (116 cases). These prompts were held
out of the September 2026 Jev rubric tuning.

| Classifier | Exact | Adjacent | Under-routing | Over-routing | p50 |
|---|---:|---:|---:|---:|---:|
| Miser (Jev) | 89.7% | 100% | 6.9% | 3.5% | 338 ms |
| Miser (heuristic) | 83.6% | 94.8% | 4.3% | 12.1% | <1 ms |

In this run Jev improved exact and adjacent accuracy and reduced over-routing,
but the heuristic under-routed less often. [The tuning report](./EVALUATION.md)
records another run with a different accuracy profile. The 52% exact and 32%
under-routing figures for OpenRouter Auto came from the **separate 25-case VPS
run** below; they are not a matched baseline for these 116 cases.

```bash
cargo run -p miser-evals -- --corpus evals/classifier_cases.jsonl --mode heuristic
# Uses JEV_API_KEY and incurs live provider charges.
cargo run -p miser-evals -- --corpus evals/classifier_cases.jsonl \
    --mode jev --config config/miser.toml --concurrency 8
```

`./scripts/classifier_benchmark.sh` runs the same classifier harness across
modes and summarizes exact/adjacent accuracy, tier distance, under/over-routing,
latency, estimated classification cost, and reported fallbacks. CI uses
accuracy floors, not the live Jev scores above. The curated `evals/cases.jsonl`
corpus is held at 100%; the larger generated corpus contains repeated prompts
and should not be treated as 2,100 independent examples.

## Head-to-head vs `typesafe/jev-router`

Historical paid comparison: 90 paired short prompts sampled across five tiers,
with answers judged 1–5 by `openai/gpt-4.1`. The competitor's providers were
restricted to exclude the free route; both routers were capped at 160 output
tokens.

| Router | Mean quality (1–5) | Reported cost | Better / worse / tied |
|---|---:|---:|---:|
| Miser | 3.80 | $0.0255 | 39 / 14 / 37 |
| `typesafe/jev-router` | 3.20 | $0.0299 | — |

Miser scored 0.60 points higher and the reported cost was about 15% lower in
this run. This is a single paid-configuration result with an LLM judge and
no human or inter-rater validation; it does not establish the result for the
competitor's default setup or for multi-step work.

From the repository root, with `OPENROUTER_API_KEY` and `MISER_API_KEY` exported
and the gateway running on `127.0.0.1:8787`:

```bash
python3 scripts/head-to-head-paid.py 90
```

## Cost and quality

On the [10-prompt completion benchmark](./QUALITY.md#completion-quality-benchmark-jev-judge),
Miser scored 0.97, OpenRouter Auto 0.90 and GPT-4.1-mini 0.86. The run's estimates
were about $0.03 for Miser and $0.005 for GPT-4.1-mini; OpenRouter Auto's model
cost was not reliably known. These numbers do not establish that Miser costs
less than either strategy at the same quality.

A historical cost illustration used the token totals of a separate 100-case
SE run and assumed 60% of traffic was free and the rest split between Claude
Sonnet 4 and GLM 5.2. Its approximate $0.125 versus $0.218 comparison (43%
lower) was an estimate under those assumptions, not measured provider billing.
That SE run scored Miser at 0.6370, below fixed Claude Sonnet 4 at 0.7324; the
0.97 score came from the separate 10-case run. The shipped tier models are
[listed in the config](../config/miser.toml); open-weight does not mean zero
inference cost.

For classification alone, one Jev benchmark estimated about $0.05 per 1,000
classifications at $0.04/M input and $0.16/M output tokens. This excludes
completion calls, quality and equivalence judging, and retries.

## VPS classification benchmark (2026-08-09)

Historical results on a 2-vCPU, 7.8 GiB RAM VPS with no GPU. The run used 25
cases and predates both the expanded corpora and the current tier table.

| Strategy | Exact | Adjacent | Under-routing | Failures | p50 | p95 |
|---|---:|---:|---:|---:|---:|---:|
| Rust heuristic | 92% | 92% | 0% | 0 | <1 ms | <1 ms |
| Cloud GPT-4.1-mini | 60% | 84% | 20% | 0 | 1.84 s | 20.69 s |
| OpenRouter Auto | 52% | 84% | 32% | 0 | 4.16 s | 6.37 s |
| Local Qwen 1.7B | 4% | 20% | 12% | 19 | 8.03 s | 12.03 s |
| Hybrid | 64% | 72% | 8% | 7 | <1 ms | 11.87 s |

[`scripts/benchmark_vps.py`](../scripts/benchmark_vps.py) takes a repository
path (default `/opt/miser`) and reads the corpus from that checkout; it will
not reproduce the original 25-case corpus on today's checkout. Its current
`hybrid_replay` row combines previously evaluated classifier outcomes; it
reports no live wall-clock latency.

## VPS completion-quality benchmark (2026-08-09, iteration 4)

A separate 10-case run from the same date, scored with the Jev judge:

| Strategy | Mean quality | Pass rate | p50 | p95 | Tokens | Est. cost |
|---|---:|---:|---:|---:|---:|---:|
| Miser Auto | 0.9283 | 80% | 10.63 s | 15.30 s | 3,808 | $0.0057 |
| GPT-4.1-mini | 0.9267 | 90% | 8.58 s | 13.45 s | 3,706 | $0.0056 |
| OpenRouter Auto | 0.8000 | 60% | 8.36 s | 21.54 s | 3,460 | unavailable |

The near-tie in mean quality and different pass rates are more useful than
assuming one strategy always wins. Gateway overhead figures published by
other vendors use different workloads and setups; these VPS runs do not
compare overhead or infrastructure cost across gateways.
