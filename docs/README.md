# Miser Documentation

- [Install Guide](./SETUP.md) — copy-paste install, keys, and agent wiring
- [Architecture and runtime behavior](./ARCHITECTURE.md) — catalog routing,
  request lifecycle, cache, sessions, classifier modes
- [Routing](./ROUTING.md) — how a tier is chosen, and how each stage is verified
- [High-Level Design](./HLD.md)
- [Low-Level Design](./LLD.md)
- [Security Model](./SECURITY.md)
- [Authentication and API keys](./AUTH.md)
- [Data-Loss Prevention (DLP)](./DLP.md) — policies, [inline PDF and OCR inspection](./DLP.md#inline-pdf-attachments),
  streaming output scanning, Sentiel events, admin APIs, e2e tests, and Lean
  formal verification
- [Benchmarks](./BENCHMARKS.md) — historical routing accuracy, cost, and VPS runs
- [Quality benchmarks](./QUALITY.md) — completion/SE quality, quality gates,
  Jev judge design and bias mitigations
- [Evaluation Methodology](./EVALUATION.md)
- [Operations Runbook](./OPERATIONS.md) — deployment, [PDF OCR setup](./OPERATIONS.md#optional-pdf-ocr-worker), and rollback
- [Ecosystem and addons](./ECOSYSTEM.md)
- [Formal specification](./SPEC.md)
- [Correctness Findings](./CORRECTNESS_FINDINGS.md) — historical record of a
  formal correctness pass

Miser is an OpenAI-compatible gateway. The documentation describes the current Rust MVP and marks planned capabilities explicitly. The default classifier is **Jev** (TypeSafe System One evaluation model) — see [Evaluation Methodology](./EVALUATION.md) for the benchmark evidence and [Operations Runbook](./OPERATIONS.md) for key rotation and fallback detection. For installation, follow the copy-paste guide in [Setup Guide](./SETUP.md).

## Start here

If you are changing how requests are routed, read [Routing](./ROUTING.md) first.
It records the invariants that the rest of the codebase is built to hold —
notably that the cheap decision is a **floor** (verification and context signals
can raise a tier, never lower it) and that a security refusal must never be
swallowed by the availability fallback.

## Reading the evidence

* **`usage.cost` does not exist on TypeSafe direct.** It is an OpenRouter billing
  addition. Classifier cost is computed locally from token counts, or not
  reported at all.
* **The corpora are not equally trustworthy.** `cases.jsonl` is hand-curated and
  held at 100% by CI. The other two are generated — the large one is 83.5%
  duplicate rows behind 347 unique prompts — and are held at accuracy floors
  instead, because demanding 100% of generated labels would encode label noise
  as truth.
* **A green corpus is not a correct gateway.** A formal correctness pass
  ([findings](./CORRECTNESS_FINDINGS.md)) fixed 15 defects — including two
  remotely-triggerable panics, a tier-allowlist bypass via the response cache,
  and cross-tenant response leakage — while every corpus score stayed
  bit-identical. All 2,277 rows are ASCII, so nothing in them exercises a
  multi-byte-character panic; none contains `improve`/`approved`, so nothing
  exercises the keyword-substring collision; and none runs `hybrid` mode, so
  nothing exercises the verification cascade. The corpora measure tier choice on
  clean English prose. They cannot see a crash, an authorization hole, or an
  accounting error, and they should not be relied on to.
