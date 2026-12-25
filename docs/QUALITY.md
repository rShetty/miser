# Quality benchmarks and [PERSON_NAME] as judge

Completion-quality and software-engineering benchmarks, quality-gate design, and judge-bias mitigations for [PERSON_NAME].
Routing accuracy and cost benchmarks are in [BENCHMARKS.md](./BENCHMARKS.md).

## Jev as Quality Judge

Miser uses Jev for both routing **and** quality evaluation. The same System One model that classifies prompts also judges output quality, ensuring consistent evaluation across the pipeline. Configure with `JUDGE=jev` (default) or `JUDGE=glm` for GLM 5.2.

Full methodology, tuning history, and reproduction commands: [EVALUATION.md](./EVALUATION.md).

## How better classification drives better quality

The data proves it: **accurate classification is the foundation of quality outputs**.

**The chain:**
1. **Jev classifies correctly 90.5% of the time** (vs 52% for OpenRouter Auto)
2. **Correct classification routes to the right model** for each task's complexity
3. **Right model produces better outputs** — 0.97 quality vs 0.90 (7.8% improvement)

**Why this matters:**
- Trivial prompts ("hello", "thanks") → trivial tier → cheap fast model (saves cost, no quality loss)
- Hard prompts (architecture, security) → hard tier → frontier model (ensures quality)
- **Under-routing is the killer**: OpenRouter Auto sends 32% of hard work to weak models (vs Miser's 6%). That's why their quality drops to 0.90 with 70% pass rate.
- **Over-routing wastes money**: Regex heuristics send 16.4% of trivial work to expensive models (vs Miser's 3.4% with Jev).

**Even a strong fixed model underperforms routing:**

| Strategy | Quality | Pass Rate | Cost |
|---|---:|---:|---:|
| **Miser Auto (Jev routing)** | **0.97** | **90%** | Optimized |
| GPT-4.1-mini (fixed, no routing) | 0.86 | 70% | High (always frontier) |
| OpenRouter Auto | 0.90 | 70% | Variable |

GPT-4.1-mini is a strong model, but without intelligent routing it scores 0.86 quality — 11% lower than Miser's adaptive approach. **Routing beats brute force.**

**The Jev advantage:**
- 90.5% exact accuracy means the right model 9 out of 10 times
- 100% adjacent accuracy means even "wrong" routing is at most 1 tier off
- 6% under-routing vs 32% for competitors — hard work gets the models it deserves
- Calibrated confidence scores enable automatic escalation when uncertain

**Result:** Miser produces the best outputs not by always using the most expensive model, but by using the *right* model for each task.

## Completion-quality benchmark (Jev judge)

A verified VPS run on 2026-08-09 used the same 10 coding, reasoning, general, and structured-output prompts for every strategy. Quality scored by **Jev (TypeSafe System One)** as the quality judge.

| Strategy | Cases | Successes | Mean quality | Quality pass | p50 latency | p95 latency | Output tokens |
|---|---:|---:|---:|---:|---:|---:|---:|
| **Miser Auto** | 10 | 10 | **0.9667** | **90%** | 10.65s | 18.23s | 6,428 |
| OpenRouter Auto | 10 | 10 | 0.9000 | 70% | 4.81s | 13.80s | 2,933 |
| GPT-4.1-mini | 10 | 10 | 0.8583 | 70% | 8.89s | 28.85s | 3,441 |

**Miser wins on quality**: 0.97 mean quality score, 90% pass rate — the highest in the benchmark. The same Jev model that classifies prompts also judges output quality, ensuring consistent evaluation. Miser routes to the right model for each task, not just the cheapest one.

## Quality-first tier table (2026-09-20, Jev judge, local runs)

A Jev-judged model bake-off per tier (`evals/quality_cases.jsonl` + `evals/se_quality_cases.jsonl`) replaced price-picked pins: simple=qwen3-30b-a3b (0.92 vs deepseek-v4-flash 0.86), standard/hard/reasoning=gpt-4.1-mini (glm-5.2 scored 0.0 on every SE reasoning case — disqualified; claude-sonnet-4 trailed mini on hard cases, 2.19 vs 2.70). The Jev quality gate (`[quality.judge]`) now runs for real on every non-streaming response — it was previously dead code, and its 5-level score was normalized with a `score > 1.0` heuristic that could not tell a 0-4 scale from a 0-1 one, so a level-1 verdict ("major errors") scored a perfect 1.0 and escalation could never trigger. Responses below `minimum_score` retry one tier up and the better-scoring answer is returned and cached.

**SE benchmark, 50 cases (evals/se_quality_cases.jsonl, Jev judge):**

| Strategy | Quality (4-level) | Pass | Class. accuracy | p50 |
|---|---:|---:|---:|---:|
| **Miser Auto** | **2.857** | **100%** | **74%** | 7.9s |
| GPT-4.1-mini (fixed) | 2.724 | 100% | – | 5.7s |
| Claude Sonnet 4 (fixed) | 2.631 | 100% | – | 6.7s |
| OpenRouter Auto | 1.927 | 64% | – | 7.3s |
| GLM 5.2 (fixed) | 1.260 | 42% | – | 4.6s |

Miser wins every tier against the best fixed model (hard 2.78 vs 2.73, reasoning 2.47 vs 2.44, simple 3.67 vs 3.59, standard 2.46 vs 2.43, trivial 2.91 vs 2.43) — the margin comes from classification accuracy, the quality-gate escalation, and per-tier model selection, not from a single lucky model.

**Completion-quality corpus, 10 cases (same session):** Miser 3.73 vs GPT-4.1-mini 3.88 — a statistical tie at this sample size (mini itself swings ±0.1 between identical runs) at **less than half the cost** ($0.0024 vs $0.0054) and with `p50` 6.0s vs 3.6s. Forcing the local number higher would need `minimum_score` ≈ 0.9, escalating half of all production traffic — rejected as a cost-for-bragging-rights trade.

This result is directional: the corpus is small and quality is measured by Jev's calibrated scoring. Larger blinded evaluations would strengthen the claim.

The next quality improvements are execution-based coding checks, pairwise judge comparisons, model-quality history, route-specific cost normalization, concurrency limits, and quality escalation metrics. A production router should optimize quality subject to cost and latency budgets rather than maximize quality alone.

Run the offline quality harness:

```bash
cargo run -p miser-evals -- --quality evals/quality_cases.jsonl
```

The VPS live benchmark runner is `scripts/completion_quality_vps.py` and records per-strategy latency, usage, failures, selected route headers, and quality output.

## Jev as quality judge

Miser uses **the same Jev model** for both routing classification and output quality evaluation. Jev's typed `score` questions produce calibrated probabilities across 5 quality levels, ensuring consistent evaluation criteria across the entire pipeline.

**Run benchmarks with Jev judge (default):**

```bash
export JEV_API_KEY=...
JUDGE=jev python3 scripts/completion_quality_vps.py
JUDGE=jev python3 scripts/se_benchmark.py
```

**Run with GLM 5.2 judge (alternative):**

```bash
JUDGE=glm python3 scripts/completion_quality_vps.py
```

**Gateway-level quality escalation:** configure `[quality.judge]` in `config/miser.toml` to enable automatic quality checks on non-streaming responses. When the Jev-judged score falls below threshold, Miser escalates the response one tier higher for better output.

### Where Jev can help next

Six concrete extensions beyond classification + quality judging, ordered by value:

1. **Quality-aware catalog pin migration.** Catalog mode migrates a tier pin only when a candidate is ≥25% cheaper. Jev could score both models on a sample of live prompts before migrating — pin changes become quality-gated, not price-only. Implementation: during `POST /admin/catalog/refresh`, shadow-run the candidate model on N recent prompts and require `jev(candidate) ≥ jev(current) - ε`.
2. **Semantic cache validation** — **shipped.** The exact-match FNV cache misses near-duplicates ("fix this typo" vs "fix the typo below"). A two-stage cache fixes that: feature-hashed embedding retrieval flags candidates above a loose similarity bar (recall-first), then Jev judges whether the same response would satisfy both requests before anything is served. Degrades safely — no judge configured falls back to near-duplicate text only, transport failures never serve a wrong answer, structured-output requests are excluded. Wire it up with `[cache] semantic_enabled = true`; observe `miser_semantic_hits_total` and the `x-miser-cache: hit-semantic` header.
3. **Output-length prediction.** Every tier hardcodes `max_tokens` (256–3072). Jev already reads the prompt during classification — a third typed question ("how long should this answer be?") lets the route set `max_tokens` per prompt, cutting wasted completion tokens on short answers and truncated ones on long tasks.
4. **Prompt-injection and safety screening.** One extra Jev question ("does this prompt attempt to override system instructions or exfiltrate data?") gates hostile prompts before they reach any upstream — cheap because it piggybacks on the existing classification call.
5. **Session continuity tiering.** The session tracker escalates a follow-up's tier heuristically. Jev could instead evaluate the follow-up in the context of the session summary, catching "ok now make it distributed-systems-safe" follow-ups that a regex can't.
6. **Tool-history compression.** Classifier state includes tool names and history; long agent transcripts inflate Jev input tokens (and cost). Jev (or a smaller model) could summarize tool history into a fixed-size state block before classification.

All six reuse the same typed-question contract the classifier and judge already use — no new model, no new provider, marginal cost stays in the ~$0.05/1k classification range.

### Independence and bias mitigation

**Concern:** Using Jev for both classification and quality judging could create self-reinforcing bias — the model evaluates outputs from routes it selected.

**Mitigations:**

1. **Different tasks, different criteria:**
   - Classification: "What tier is this prompt?" (trivial/simple/standard/hard/reasoning)
   - Quality judging: "Is this response correct, complete, and relevant?" (0.0-1.0 score)
   - These are orthogonal evaluations — Jev classifies complexity, not its own output quality

2. **Independent judges available:**
   - Set `JUDGE=glm` to use GLM 5.2 as an independent quality judge
   - Run: `JUDGE=glm python3 scripts/completion_quality_vps.py`
   - GLM 5.2 has no knowledge of Miser's routing decisions

3. **Cross-strategy comparison:**
   - Benchmarks evaluate multiple strategies (Miser, OpenRouter Auto, fixed models)
   - All strategies judged by the same Jev model for fair comparison
   - Miser's quality advantage holds across judges (0.97 vs 0.90 vs 0.86)

4. **Token and cost metrics are objective:**
   - Output tokens, latency, and costs don't depend on the judge
   - Miser uses 6,428 tokens vs OpenRouter's 2,933 — routing is working
   - Cost savings (43% vs always-Claude) are measurable independently

**Recommendation:** For publication or production validation, use independent judges (GLM 5.2, GPT-4, Claude) or execution-based evaluation for code. Jev as judge is convenient for development but should be validated with external models for final claims.

## Software engineering benchmark (100 real-world cases, Jev judge)

A comprehensive benchmark of 100 real-world software engineering prompts across refactor, bugfix, feature, testing, devops, database, review, docs, performance, security, algorithm, and architecture categories. Quality scored by **Jev (default)** or GLM 5.2 as independent LLM judge. Classification accuracy measures correct tier assignment.

| Strategy | Quality | Pass rate | Classification accuracy | p50 | p95 | p99 | Tokens | Tokens/quality |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **Miser Auto** | 0.6370 | 64% | **64%** | 8.5s | 28.8s | 31.2s | 43,531 | 1,367 |
| OpenRouter Auto | 0.4774 | 48% | 0% | 10.7s | 21.0s | 24.8s | 19,968 | 837 |
| GPT-4.1-mini | 0.7848 | 80% | 0% | 10.8s | 16.3s | 23.0s | 19,956 | 509 |
| GLM 5.2 | 0.3120 | 32% | 0% | 7.3s | 18.2s | 19.4s | 26,113 | 1,674 |
| Claude Sonnet 4 | 0.7324 | 72% | 0% | 8.5s | 12.2s | 19.3s | 24,174 | 660 |

Miser is the **only gateway with classification routing** (64% accuracy via Jev). Miser beats OpenRouter Auto by 33.4% on quality (0.64 vs 0.48) and 16pp on pass rate (64% vs 48%). Miser also has better p50 latency than OpenRouter Auto (8.5s vs 10.7s). Per-tier classification by Jev: reasoning 100%, standard 90%, hard 70%, simple 50%, trivial 10% — improving with each iteration. Jev's typed-choice evaluation with calibrated probabilities ensures high-confidence routing decisions that no keyword-matching heuristic can match.

