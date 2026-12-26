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

## Production routing smoke test after the first-turn Jev change

Eight uncached `auto` streaming requests through the deployed gateway after
[PR #146](https://github.com/rShetty/miser/pull/146). Each request had fresh
session context and a 32-token output cap. Two clients ran at a time. Every
request reported `x-miser-classifier: jev`. Time to headers includes the
network, gateway, and upstream response; this test did not score generated
answers or measure complete response latency.

| Probe | Jev task | Confidence | Advisory effort | Proposed → final tier | Selected model | HTTP | Headers (ms) |
|---|---|---:|---|---|---|---:|---:|
| Bare arithmetic | Chat | 0.98 | Low | Trivial | `mistralai/mistral-nemo` | 200 | 1,056 |
| Simple explanation | Chat | 0.99 | Low | Simple | `qwen/qwen3-30b-a3b-instruct-2507` | 429 | 1,248 |
| Blood mutex Q&A with an API excerpt | Chat | 0.44 | Medium | Reasoning | `z-ai/glm-5.3` | 200 | 1,736 |
| Return code without running it | Coding | 0.65 | Low | Simple | `qwen/qwen3-30b-a3b-instruct-2507` | 429 | 888 |
| Q&A with tools declared | Chat | 0.96 | Low | Simple → Standard | `openai/gpt-4.1-mini` | 200 | 809 |
| Implement the Blood store and run checks | Agentic | 0.98 | Medium | Hard | `z-ai/glm-5.3` | 200 | 1,283 |
| Formal proof | Reasoning | 0.99 | High | Reasoning | `z-ai/glm-5.3` | 200 | 1,977 |
| Original Blood feasibility question, no reference | Coding | 0.41 | Medium | Standard | `openai/gpt-4.1-mini` | 200 | 1,991 |

A single tier means Jev's recommendation was unchanged. The Q&A with tools
was raised by `tools_declared`; the implementation was already Hard before
any tool results. The effort label did not change provider settings. Both
requests on the Simple route returned `429`, and the grounded Blood question
still reached the top tier at low confidence. That makes Simple-route
availability and unnecessary upgrades on grounded questions useful regression
cases. Eight probes do not establish a production failure rate.

### Matched Blood key-value store build

Fresh OMP sessions used the same Blood 0.0.23 compiler, local references,
implementation prompt, model pins, and 16-request cap. Both gateways used live
Jev and the same upstream completion configuration. The candidate added the
first-turn rubric and the effort question together, so this pair does not
isolate their effects. The independent verifier passed all three tests on the
known-good store before scoring the generated implementations.

| Measurement | Previous rubric | Candidate rubric |
|---|---:|---:|
| First route | Standard → `openai/gpt-4.1-mini` | Hard → `z-ai/glm-5.3` |
| Routed requests | 16 | 16 |
| Implementation result | No source file | Draft rejected by the Blood compiler |
| Independent tests passed | 0/3 | 0/3 |
| Wall time (s) | 145.17 | 145.19 |
| Ledger input tokens | 174,384 | 333,216 |
| Ledger output tokens | 924 | 23,143 |
| Total ledger tokens | 175,308 | 356,359 |

Earlier Hard routing produced a draft, not a working implementation, and
used about twice as many recorded tokens in this pair. The ledger can estimate
tokens when an upstream stream omits usage; these totals are not provider
billing. Repeat this comparison under the same budget and score passing work
before drawing a cost or quality conclusion.

## Scanned and mixed PDF OCR

One matched run on a 2-vCPU VPS, with each benchmark process limited to one CPU
and no network. Eight synthetic one-page English PDFs cover upright image-only,
mixed selectable/raster, physically rotated, and degraded scans. Each class has
one positive and one negative for email, API key, and Aadhaar. The built-in DLP
rules were scored against the source text (12/12 positives; 0/12 false positives)
and PDFium 161.0.8216.0 + Tesseract 5.5.4 output, with the same pinned language
assets and fixtures across the two OCR modes.

| Tesseract mode | Email | API key | Aadhaar | False positives | p50 / p95 | Peak process RSS |
|---|---:|---:|---:|---:|---:|---:|
| AUTO | 3/4 | 3/4 | 3/4 | 0/12 | 100 / 115 ms | 71.6 MiB |
| AUTO_OSD | 4/4 | 4/4 | 4/4 | 0/12 | 192 / 200 ms | 130.4 MiB |

AUTO completed OCR but missed every finding on the rotated scan. Orientation
and script detection recovered those findings and is enabled by default. Timings
cover one render-and-recognize operation including Tesseract initialization;
not process startup, gateway requests, Presidio, or full-size document latency.
The RSS is the peak of each Python benchmark process. This small corpus is a
smoke benchmark, not an estimate of real-world DLP recall.

```bash
uv sync --project addons/pdf-ocr --locked --python 3.13
cargo build --release --locked -p miser-evals
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
addons/pdf-ocr/fetch-tessdata.sh "$work/tessdata"
OMP_THREAD_LIMIT=1 addons/pdf-ocr/.venv/bin/python -B addons/pdf-ocr/benchmark.py \
  --miser-evals target/release/miser-evals --tessdata "$work/tessdata"
```

Add `--no-orientation` for the matched baseline. No production requests,
credentials, or external model calls are used by this benchmark.

### Production PDF acceptance

On the VPS running [the PDF OCR release](https://github.com/rShetty/miser/pull/150)
(`7ec0ee7`), test requests reached the running production gateway on loopback.
The tests used synthetic documents and temporary policies and keys. The public
readiness endpoint was checked separately.

| Scope | Passed | Coverage |
|---|---:|---|
| Selectable-text PDFs | 11/11 | Clean and monitor forwarding, page text, metadata and annotations, Presidio, unsupported redaction, malformed and encrypted markers, and text-only behavior without OCR |
| Scanned and mixed PDFs | 12/12 | Clean, monitor and shadow forwarding, image-only, mixed, rotated and degraded scans, redaction refusal, incomplete recognition, page and pixel limits, and worker unavailability |
| Persistent monitor rollout | 4/4 | Selectable-text and raster requests were allowed and both shadow counters rose; existing plaintext credential blocks still returned `403` under both governing policies |

The model returned all three expected image-only references after selecting an
upstream OCR parser. Miser's local OCR supplied DLP findings, not model input.
No raw fixture values appeared in the gateway journal, and the temporary keys
and policies were removed. These functional probes are not a recall or latency
benchmark for customer PDFs. Production PDF inspection was enabled in monitor
shadows only; the standard deployment still leaves OCR opt-in.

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
