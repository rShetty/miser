# Evaluation Methodology

## Corpus

`evals/cases.jsonl` is versioned and contains labeled OpenAI-compatible requests. Labels are not included in the classifier input. Add cases for coding, general chat, ambiguity, tool use, structured output, long context, adversarial keywords, multi-turn context, and overrides.

`evals/classifier_cases.jsonl` is a 116-case prompt-classification corpus: per-tier coverage, lexical traps that embed tier keywords in low-work prompts, read-only vs mutating tool use, tool-history chains, multi-turn context, and structured-output requests. Use it for classifier benchmarking; `scripts/classifier_benchmark.sh` defaults to it.

Labeling doctrine for tiers: a request answerable by a single short factual sentence is `trivial` regardless of technical jargon it names; producing an artifact (regex, command, snippet) or explaining a concept is `simple`; multi-file feature/debug/infrastructure work is `standard`; system design at scale, incident analysis, threat models, and cross-service migrations are `hard`; formal proofs and derivations are `reasoning`.

### Jev tuning result (2026-09-20, model `jev-1.13.0`)

Tuning corpus: `evals/classifier_cases_large.jsonl` (2100 prompts across web, infra, data, security, SRE, and theory domains; generator: `scripts/generate_classifier_corpus.py`). Held-out: `evals/classifier_cases.jsonl` (116 cases, adversarial traps, tool use, multi-turn). Three rubric iterations on the tuning corpus only; the held-out set was never used for tuning. `evals/cases.jsonl` is the legacy heuristic-corpus: its labels predate the tier doctrine above (any agentic action is labeled hard) and it over-credits keyword matching — use the `classifier_cases*` corpora for classifier benchmarking.

| corpus | classifier | exact | adjacent | MAE | under | over | p50 ms | notes |
|---|---|---|---|---|---|---|---|---|
| tuning (2100) | heuristic | 0.789 | 0.937 | 0.289 | 0.106 | 0.106 | 0 | zero-cost |
| tuning (2100) | jev | 0.978 | 1.000 | 0.022 | 0.009 | 0.014 | 363 | ~2.0M tokens, ~$0.10/run |
| held-out (116) | heuristic | 0.741 | 0.905 | 0.388 | 0.095 | 0.164 | 0 | zero-cost |
| held-out (116) | jev | 0.905 | 1.000 | 0.095 | 0.060 | 0.034 | 336 | serial run, final shipping rubric |

In this historical run, Jev traded a roughly 340 ms median call for higher
accuracy and lower under-routing than its heuristic baseline. The
[benchmark report](./BENCHMARKS.md) lists another run with different
under-routing results. Jev can see tool names and history, but gateway policy
independently floors tool declarations and tool history; evaluator results
below are classifier measurements, not end-to-end routing measurements.

## Metrics

- Exact accuracy: predicted tier equals expected tier.
- Adjacent accuracy: ordinal tier distance is at most one.
- Confusion matrix: expected rows and predicted columns.
- Under-routing rate: predicted tier is below expected tier.
- Over-routing rate: predicted tier is above expected tier.
- Mean absolute tier distance.
- p50/p95/p99 classifier latency.
- Classifier failure and timeout rate.
- Estimated classifier cost from token counts and configured evaluator prices;
  the counterfactual uses the same token counts and is not completion billing.

## Commands

```bash
cargo run -p miser-evals -- --mode heuristic --corpus evals/classifier_cases.jsonl
cargo run -p miser-evals -- --mode local_llm --corpus evals/classifier_cases.jsonl --config config/miser.toml
cargo run -p miser-evals -- --mode cloud_llm --corpus evals/classifier_cases.jsonl --config config/miser.toml
cargo run -p miser-evals -- --mode jev --corpus evals/classifier_cases.jsonl --config config/miser.toml
scripts/classifier_benchmark.sh evals/classifier_cases.jsonl heuristic local_llm cloud_llm hybrid jev
```

`--config` supplies endpoint settings (model, base URL, timeout, API key). Keys resolve from the environment when absent from the config: `JEV_API_KEY` for the Jev evaluation endpoint, `OPENROUTER_API_KEY` for `cloud_llm`. `scripts/classifier_benchmark.sh` prints a per-mode exact/adjacent accuracy and p50/avg latency comparison table.

Provide a running endpoint for `local_llm`. The benchmark script skips Jev
without `JEV_API_KEY` and both cloud and hybrid runs without
`OPENROUTER_API_KEY`. Use `MISER_CONFIG` to select a different config for the
script. Score all modes against the same corpus and record the model name,
endpoint, hardware, concurrency, timeout, and date.

## Benchmark rules

- Keep labels outside the model-visible request.
- Balance tiers and workload categories.
- Include short hard/reasoning prompts and long trivial/simple prompts.
- Include lexical traps so keyword matching is measurable rather than hidden.
- Keep valid overrides separate from semantic accuracy.
- Do not tune and report on the same hidden cases.
- Report failures separately from default-tier predictions.
- Treat under-routing as more dangerous than over-routing for production code, security, financial, and incident prompts.

## Reading routing decisions

On uncached completions, `x-miser-classified-tier` is the tier proposed by the
classifier and `x-miser-task` is its task category, when available.
`x-miser-tier-floor` appears only when a policy rule or session continuity
raised the initial tier. `x-miser-tier` is the tier that served the response;
it can be higher after a quality retry even without a tier floor. Cached
completions do not make a fresh classification and omit the new headers.

## First-turn coding routes

Evaluate “return source code I will verify” separately from “change this
workspace and run its checks.” Jev can classify the second request as Agentic
before there are any tool results. Merely naming the tests a caller will run
is not an execution request. Standard remains the low-confidence floor.

`x-miser-reasoning-effort` is a Jev recommendation (`low`, `medium`, or `high`);
it does not change provider settings. Compare implementation routes by compiler
or test success within a fixed budget, not by Hard-tier frequency alone.
Include cheap, grounded questions as over-routing controls.

## Interpretation

Accuracy alone does not establish cost savings. Compare quality and cost of routed completions against a fixed strong-model baseline. A classifier is useful only when its reduced model spend outweighs classification cost and quality-recovery retries. Keep a conservative default and provide explicit route overrides for users.
