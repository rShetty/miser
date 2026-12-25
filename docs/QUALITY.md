# Quality benchmarks and Jev as judge

Classification accuracy measures tier choice, not whether the answer is
correct. The historical runs below compare completions under specific model
and gateway settings. They are directional evidence, not a guarantee that
Miser will outperform a fixed model or a competing router.

## Completion-quality benchmark (Jev judge)

A VPS run on 2026-08-09 used the same 10 coding, reasoning, general, and
structured-output prompts for each strategy. Jev scored the output.

| Strategy | Successes | Mean quality | Pass rate | p50 | p95 | Tokens |
|---|---:|---:|---:|---:|---:|---:|
| Miser Auto | 10 | 0.9667 | 90% | 10.65 s | 18.23 s | 6,428 |
| OpenRouter Auto | 10 | 0.9000 | 70% | 4.81 s | 13.80 s | 2,933 |
| GPT-4.1-mini | 10 | 0.8583 | 70% | 8.89 s | 28.85 s | 3,441 |

Miser scored highest on this 10-case run while taking longer at the median.
[A separate iteration](./BENCHMARKS.md#vps-completion-quality-benchmark-2026-08-09-iteration-4)
produced a near-tie in mean quality with GPT-4.1-mini. Neither run isolates
which contribution came from classification, the selected models, or retries.

## Quality-first tier table (2026-09-20, Jev judge, local runs)

The historical model bake-off used `evals/quality_cases.jsonl` and
`evals/se_quality_cases.jsonl`. It informed fixed model selections rather than
choosing only by price. The table below is the 50-case SE run, not a benchmark
of today's [shipped route table](../config/miser.toml).

| Strategy | Quality (0–4 scale) | Pass | Class. accuracy | p50 |
|---|---:|---:|---:|---:|
| Miser Auto | 2.857 | 100% | 74% | 7.9 s |
| GPT-4.1-mini (fixed) | 2.724 | 100% | — | 5.7 s |
| Claude Sonnet 4 (fixed) | 2.631 | 100% | — | 6.7 s |
| OpenRouter Auto | 1.927 | 64% | — | 7.3 s |
| GLM 5.2 (fixed) | 1.260 | 42% | — | 4.6 s |

On the 10-case completion corpus in the same session, Miser scored 3.73 vs
3.88 for GPT-4.1-mini, at an estimated $0.0024 vs $0.0054 and p50 of 6.0 s
vs 3.6 s. The sample is too small to establish a meaningful score difference.

## Software engineering benchmark (100 real-world cases, Jev judge)

This separate historical run covers `evals/se_realworld_cases.jsonl`. It is not
what the checked-in `scripts/se_benchmark.py` loads by default: that script
uses the 50-case `evals/se_quality_cases.jsonl`.

| Strategy | Quality | Pass rate | Classification accuracy | p50 | p95 | p99 | Tokens |
|---|---:|---:|---:|---:|---:|---:|---:|
| Miser Auto | 0.6370 | 64% | 64% | 8.5 s | 28.8 s | 31.2 s | 43,531 |
| OpenRouter Auto | 0.4774 | 48% | — | 10.7 s | 21.0 s | 24.8 s | 19,968 |
| GPT-4.1-mini | 0.7848 | 80% | — | 10.8 s | 16.3 s | 23.0 s | 19,956 |
| GLM 5.2 | 0.3120 | 32% | — | 7.3 s | 18.2 s | 19.4 s | 26,113 |
| Claude Sonnet 4 | 0.7324 | 72% | — | 8.5 s | 12.2 s | 19.4 s | 24,174 |

Miser scored above OpenRouter Auto on this workload and below the fixed
GPT-4.1-mini and Claude Sonnet 4 strategies. The other strategies did not
report comparable tier labels. See [Benchmarks](./BENCHMARKS.md) for why cost
estimates from this run cannot be combined with scores from the 10-case run.

## Running quality evaluations

The offline harness checks required content and structured-output JSON validity
in supplied completions. It does not generate completions or call a judge.
Set `MISER_QUALITY_OUTPUT_<id>` for each case you want to score; missing
outputs are reported as unscored and do not enter the aggregate. For example:

```bash
# First inspect the IDs in the selected corpus.
jq -r .id evals/quality_cases.jsonl
# Replace CASE_ID with an ID above and load a completion from a local file.
env "MISER_QUALITY_OUTPUT_CASE_ID=$(cat response.txt)" \
  cargo run -p miser-evals -- --quality evals/quality_cases.jsonl
```

For live runs, the Python scripts read their corpora from `/opt/miser` and
expect the gateway on `127.0.0.1:8787`. Export `OPENROUTER_API_KEY` for the
baselines and `JEV_API_KEY` for the default Jev judge. The scripts use different
variables for the gateway credential:

```bash
export MISER_GATEWAY_KEY='replace-with-your-gateway-key'
export MISER_USER_KEY="$MISER_GATEWAY_KEY"
JUDGE=jev python3 scripts/completion_quality_vps.py  # 10-case corpus
JUDGE=jev python3 scripts/se_benchmark.py          # 50-case corpus
JUDGE=glm python3 scripts/completion_quality_vps.py  # GLM 5.2 judge instead
```

`JUDGE` selects the judge for those scripts only; it does not configure the
running gateway. If using Vercel AI Gateway, set `JEV_BASE_URL`, `JEV_PATH`,
and `JEV_MODEL` for the scripts in addition to configuring the gateway.
These runs call live providers and incur charges. Record the configuration,
model IDs, judge, and corpus with any published results.

## Gateway quality gate and judge limitations

`[quality]` enables scoring on fresh, successful non-streaming completions.
`[quality.judge]` configures the optional Jev score; deterministic checks are
the fallback when a judge score is unavailable. Tool-only turns are not sent
to the prose judge. A low score can trigger at most one permitted next-tier
retry, subject to budget and whether the next route actually changes models.

Using Jev for both classification and quality scoring gives consistent rubrics
but not independent quality evidence. Compare strategies on identical prompts
with the same judge and report latency, provider usage, failures, and cost
alongside scores. For coding workloads, prefer execution-based tests and a
blinded independent judge when possible. The small corpora above are not a
substitute for production workload validation.
