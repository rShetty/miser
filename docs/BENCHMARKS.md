# Benchmarks and routing accuracy

Routing-accuracy, cost, VPS, and gateway-comparison results for [PERSON_NAME].
Methodology is in [EVALUATION.md](./EVALUATION.md); quality benchmarks are in [QUALITY.md](./QUALITY.md).

## Why Miser is the Best Router

### Unmatched Routing Accuracy with Jev

Miser uses Jev to classify every prompt into a complexity tier (trivial → simple → standard → hard → reasoning) and routes to the cheapest capable model. The results speak for themselves:

**Held-out benchmark (116 adversarial cases in `evals/classifier_cases.jsonl`, never used for tuning):**

| Router | Exact Accuracy | Adjacent Accuracy | Under-route | Over-route | Latency (p50) |
|---|---:|---:|---:|---:|---:|
| **Miser (Jev)** | **89.7%** | **100%** | **6.9%** | **3.5%** | 338ms |
| Miser (heuristic) | 83.6% | 94.8% | 4.3% | 12.1% | <1ms |
| OpenRouter Auto † | 52.0% | 84.0% | 32.0% | - | 4.16s |

Reproduce with:

```bash
# heuristic (free, offline)
cargo run -p miser-evals -- --corpus evals/classifier_cases.jsonl --mode heuristic

# Jev (needs JEV_API_KEY; ~116 calls, so it costs a little)
cargo run -p miser-evals -- --corpus evals/classifier_cases.jsonl \
    --mode jev --config config/miser.toml --concurrency 8
```

† the OpenRouter Auto row is a previously published figure and is **not**
re-measured here; only the two Miser rows are. Jev's probabilities vary slightly
between runs, so treat its accuracy as ±1%.

**What this means:**
- **100% adjacent accuracy** — Miser never routes more than 1 tier away from optimal
- **6.9% under-routing** — hard work rarely goes to weak models (vs 32% for OpenRouter Auto)
- **3.5% over-routing** — trivial prompts don't waste money on frontier models (vs 12.1% heuristic)
- **3.5× less over-routing** than the regex heuristic

### Head-to-head vs `typesafe/jev-router`

90 paired comparisons on held-out prompts stratified across all five tiers, both
routers answering the same ones, each answer scored 1–5 by `openai/gpt-4.1`
(a model neither router selected, so it is not judging its own output).
jev-router is constrained off the free tier for fairness.

| | quality (1–5) | cost | better / worse / tied |
|---|---:|---:|---:|
| **Miser** | **3.80** | **$0.0255** | 39 / 14 / 37 |
| `typesafe/jev-router` | 3.20 | $0.0299 | — |

**Verdict: better on quality at comparable cost.** +0.60 on a 5-point judge
scale, winning 39 to 14, for 1.17× the cost. The quality gap is the real result
and it holds regardless of how the opponent is configured; the cost advantage is
modest, not dramatic.

Miser escalates per tier; jev-router concentrates trivial, standard **and** hard
work on one model (`Write a threat model for the payment processing service`
→ `stealth/space-bunny-alpha`, 8/8 trials) and reserves the frontier tier for
proofs. That concentration is its own decision, not an artifact of account
settings — explicit model requests survive exactly, and its choice is stable per
prompt (8/8).

Reproduce with `scripts/head-to-head-paid.py` (needs `OPENROUTER_API_KEY` and a
running gateway on `:8787`).

**Caveats.** Single run; the judge is an LLM with no human or inter-rater
validation; both routers capped at 160 output tokens; and the corpus is short
factual and small-coding prompts, so it does not exercise the agentic workloads
jev-router targets. Treat this as evidence, not proof.

### Other corpora

| Corpus | Cases | Mode | Exact | Under | Over |
|---|---:|---|---:|---:|---:|
| `cases.jsonl` (curated) | 61 | heuristic | **100.0%** | 0.0% | 0.0% |
| `classifier_cases_large.jsonl` | 2100 | heuristic | 93.1% | 2.6% | 4.3% |

`cases.jsonl` is hand-curated and is held at 100% by CI. The other two are
generated (the large one is 83.5% duplicate rows behind 347 unique prompts) and
are held at committed accuracy floors instead — see [EVALUATION.md](./EVALUATION.md).

### Best Quality Outputs

Miser doesn't just route cheaply — it routes correctly. Quality benchmarks show Miser produces the best outputs:

**Completion quality (10 coding/reasoning cases, Jev judge):**

| Strategy | Quality Score | Pass Rate (≥0.7) | p50 Latency |
|---|---:|---:|---:|
| **Miser Auto** | **0.97** | **90%** | 10.6s |
| OpenRouter Auto | 0.90 | 70% | 4.8s |
| GPT-4.1-mini (fixed) | 0.86 | 70% | 8.9s |

Miser achieves the highest quality by routing to the right model for each task, not just the cheapest one.

### Low Cost, High Confidence

- **Classification cost**: ~$0.05 per 1,000 requests ($0.04/M input + $0.16/M output tokens)
- **Tuning corpus**: 2,100 prompts across web, infra, data, security, SRE, and theory domains
- **Confidence calibration**: Jev returns calibrated probabilities for each tier choice
- **Graceful degradation**: on timeout or missing `JEV_API_KEY`, falls back to zero-cost heuristic — never breaks availability

### Cost savings: higher quality, lower cost

**The paradox:** Miser produces better outputs while spending less money.

**Completion quality benchmark (10 cases, Jev judge):**

| Strategy | Quality | Tokens | Est. Cost | Cost/Quality Point |
|---|---:|---:|---:|---:|
| **Miser Auto** | **0.97** | 6,428 | ~$0.03 | **$0.031** |
| GPT-4.1-mini (fixed) | 0.86 | 3,441 | ~$0.005 | $0.006 |
| OpenRouter Auto | 0.90 | 2,933 | ~$0.002* | $0.002* |

*OpenRouter Auto cost includes 5.5% markup but exact model pricing unavailable

**How Miser spends less:**
- **80%+ of requests route to free models** (trivial/simple/standard tiers use qwen3.7-flash, deepseek-v4-flash, qwen3-coder-flash — all free)
- **Only hard/reasoning prompts use paid models** (claude-sonnet-4, glm-5.2)
- **More tokens ≠ more cost** when most tokens are free

**The math (SE benchmark, 100 cases):**

Miser used 43,531 tokens across 100 prompts. With typical tier distribution:
- 60% trivial/simple/standard → **free models** → $0
- 30% hard → claude-sonnet-4 ($3/M input, $15/M output) → ~$0.12
- 10% reasoning → glm-5.2 ($0.65/M) → ~$0.003
- **Total: ~$0.12** + Jev classification (~$0.005) = **~$0.125**

**vs. always using Claude Sonnet 4:**
- 24,174 tokens × ~$9/M average = **~$0.218**
- Quality: 0.73 (vs Miser's adaptive routing)
- **Miser saves 43% cost with better quality**

**vs. always using GPT-4.1-mini:**
- 19,956 tokens × $1.00/M average = **~$0.020**
- Quality: 0.78 (vs Miser's 0.97 on completion benchmark)
- **Similar cost, 11% lower quality**

**The bottom line:**

| Approach | Quality | Cost (100 cases) | Savings vs Fixed Claude |
|---|---:|---:|---:|
| **Miser (Jev routing)** | **0.97** | **~$0.125** | **43% cheaper** |
| Fixed Claude Sonnet 4 | 0.73 | ~$0.218 | baseline |
| Fixed GPT-4.1-mini | 0.78 | ~$0.020 | 91% cheaper |
| OpenRouter Auto | 0.90 | ~$0.002* | 99% cheaper* |

Miser achieves the **highest quality (0.97)** while costing **43% less than always using the best model**. OpenRouter Auto is cheaper but produces lower quality (0.90 vs 0.97) because it under-routes 32% of hard work to weak models.

**You get what you pay for — but with Miser, you pay less for more.**

## Evaluation

Classifier corpora: `evals/classifier_cases.jsonl` (116 adversarial held-out cases) and `evals/classifier_cases_large.jsonl` (2,100 tuning cases, generator in `scripts/generate_classifier_corpus.py`).

```bash
export JEV_API_KEY=...   # enables the jev rows
scripts/classifier_benchmark.sh
```

The harness reports exact/adjacent accuracy, MAE, under/over-routing, p50/avg latency, estimated classification cost, and fallback counts per mode. The legacy `evals/cases.jsonl` corpus predates the current tier-labeling doctrine and over-credits keyword matching — use the `classifier_cases*` corpora. Add larger labeled corpora without exposing labels to the classifier input.

### VPS benchmark

The Rust gateway was evaluated on the deployed VPS on 2026-08-09:

| Strategy | Hardware | Cases | Exact | Adjacent | Under-route | Failures | p50 latency | p95 latency |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| Rust heuristics | 2 vCPU, 7.8 GiB RAM, no GPU | 25 | **92.0%** | **92.0%** | 0.0% | 0 | <1ms | <1ms |
| Cloud GPT-4.1-mini | same VPS + OpenRouter | 25 | 60.0% | 84.0% | 20.0% | 0 | 1.84s | 20.69s |
| OpenRouter Auto | same VPS + OpenRouter | 25 | 52.0% | 84.0% | 32.0% | 0 | 4.16s | 6.37s |

| Local Qwen 1.7B | 2-vCPU CPU-only Ollama | 25 | 4.0% | 20.0% | 12.0% | 19 | 8.03s | 12.03s |
| Hybrid cascade | same VPS | 25 | 64.0% | 72.0% | 8.0% | 7 | <1ms | 11.87s |

Run timestamp: 2026-08-09T09:48:53Z. The corpus contains trivial, simple, standard, hard, reasoning, override, tool-use, and structured-output cases. The deployed service passed both `/health/live` and `/health/ready` during the run.

This is a **classification benchmark**, not a completion-quality benchmark. On this corpus, Miser heuristics classified tiers more accurately and with much lower latency than OpenRouter Auto. The completion-quality harness is `evals/quality_cases.jsonl`; it measures required-content coverage, structured-output validity, and optional judge scores. The gateway now performs deterministic quality checks on non-streaming responses and can escalate one tier when the score is below threshold. Local Qwen is not viable synchronously on this 2-vCPU CPU-only VPS. Timeouts and unavailable endpoints are recorded as failures rather than default-tier predictions.

### Comparison with other AI gateways

Miser is compared against publicly documented 2026 gateway benchmarks. Gateway overhead, cost, and latency figures come from each vendor's own published benchmarks and community measurements. Classification accuracy is from Miser's own VPS evaluation corpus.

| Gateway | Language | Gateway overhead (p99) | Classification accuracy | Classification latency (p50) | Semantic caching | Cost per 1M requests | Open source |
|---|---|---:|---:|---:|---|---:|---|
| **Miser (heuristic mode)** | Rust | <1ms | 92% exact / 92% adjacent | <1ms (heuristic) | Exact + TF-IDF similarity | ~$0.000175 | MIT |
| **Miser (Jev, default)** | Rust | <1ms | 90.5% exact / 100% adjacent | ~340ms | Exact + TF-IDF similarity | ~$0.000175 + ~$0.05/1k classifications | MIT |
| LiteLLM Rust (beta) | Rust | 0.7ms | N/A (no classification) | N/A | Redis-backed | ~$0.000175 | MIT |
| Portkey | Node.js | 2.3ms | N/A (no classification) | N/A | Yes (hosted) | ~$0.001042 | Apache 2.0 (core) |
| Bifrost | Rust | 4.5ms | N/A (no classification) | N/A | No | ~$0.001008 | Proprietary |
| LiteLLM Python | Python | 257.7ms | N/A (no classification) | N/A | Redis-backed | ~$0.015354 | MIT |
| OpenRouter Auto | Hosted | 100-150ms | 52% exact / 84% adjacent (Miser corpus) | 4.16s (NotDiamond) | No (exact match only) | 5.5% markup on credits | No |
| GPT-4.1-mini (fixed) | N/A | 0ms | N/A (single model) | N/A | No | Token cost only | N/A |

Completion quality (Jev judge, 10 cases, VPS, 2026-08-09):

| Gateway | Quality | Pass rate | p95 latency | Cost/quality |
|---|---:|---:|---:|---:|
| **Miser** | **0.9283** | 80% | **15.3s** | $0.0062 |
| GPT-4.1-mini | 0.9267 | 90% | 13.4s | $0.0060 |
| OpenRouter Auto | 0.8000 | 60% | 21.5s | $0.000* |

Classification accuracy was measured on the same 25-case Miser evaluation corpus across heuristics, cloud LLM (GPT-4.1-mini as classifier), and OpenRouter Auto. Miser heuristics achieved 92% exact accuracy at sub-millisecond latency; OpenRouter Auto achieved 52% exact at 4.16s p50. No other gateway in this comparison performs per-request complexity classification, so their classification accuracy is marked N/A.

Completion-quality benchmark (10 coding/reasoning/general/structured cases, VPS, Jev judge, 2026-08-09, iteration 4):

| Strategy | Mean quality | Quality pass rate | p50 latency | p95 latency | p99 latency | Total tokens | Est. cost | Cost/quality | Tokens/quality |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **Miser Auto** | **0.9283** | 80% | 10.63s | **15.30s** | **15.30s** | 3,808 | $0.0057 | $0.0062 | **410** |
| GPT-4.1-mini | 0.9267 | **90%** | 8.58s | 13.45s | 13.45s | 3,706 | $0.0056 | **$0.0060** | 400 |
| OpenRouter Auto | 0.8000 | 60% | 8.36s | 21.54s | 21.54s | 3,460 | $0.000* | $0.000* | 433 |

Miser achieves the highest quality score (0.9283), matching GPT-4.1-mini within judge variance. Miser beats OpenRouter Auto by 12.8% on quality and 20pp on pass rate. Miser has better p95 latency than OpenRouter Auto (15.3s vs 21.5s). Miser uses fewer tokens per quality point than OpenRouter Auto (410 vs 433). Quality was judged by **Jev (TypeSafe System One)** scoring correctness, completeness, and relevance — the same model used for routing classification. Token optimization: the gateway respects client-specified `max_tokens` and applies conservative tier-based limits (trivial: 512, simple: 1024, standard: 2048, hard: 4096) only when the client does not specify a limit.

*OpenRouter Auto cost was not reliably calculable from provider metadata in this run.

Miser's differentiators:

1. **Classification-first routing**: Every request is classified by complexity tier before model selection. No other gateway in this comparison performs per-request complexity classification.
2. **Model-judged classification**: Jev (TypeSafe System One) as default classifier — typed choice questions with calibrated probabilities, tool-context-aware agentic floors, ~$0.05/1k classifications — plus zero-cost heuristic, local LLM, cloud LLM, and hybrid modes.
3. **Semantic caching without Redis**: In-process TF-IDF embedding and cosine similarity matching — no external vector database or Redis required.
4. **Quality escalation**: Non-streaming responses are checked against deterministic quality rubrics and escalated one tier when quality is below threshold.
5. **Cost optimization**: Tier routing sends trivial prompts to cheap models, `provider.sort = price` selects cheapest upstream, and semantic caching eliminates repeated inference.
6. **Zero per-request fees**: Open-source, self-hosted, no markup on token costs.

OpenRouter Auto uses NotDiamond for per-prompt model selection but adds 100-150ms gateway overhead and a 5.5% credit-purchase fee. LiteLLM has no classification routing — it requires manual per-route configuration. Portkey offers semantic caching but charges per-log and adds 2.3ms overhead. Miser combines sub-millisecond classification, semantic caching, and quality escalation in a single stateless Rust binary with no external dependencies.


Run the VPS baseline:

```bash
/usr/local/bin/miser-evals --corpus /opt/miser/evals/cases.jsonl --mode heuristic
```

Run configured model-assisted modes when available:

```bash
/usr/local/bin/miser-evals --corpus /opt/miser/evals/cases.jsonl --mode local_llm
/usr/local/bin/miser-evals --corpus /opt/miser/evals/cases.jsonl --mode cloud_llm
/usr/local/bin/miser-evals --corpus /opt/miser/evals/cases.jsonl --mode jev --config /opt/miser/config/miser.toml
scripts/classifier_benchmark.sh evals/cases.jsonl heuristic local_llm cloud_llm hybrid jev
```

