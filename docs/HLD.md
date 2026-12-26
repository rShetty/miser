# High-Level Design

## Purpose and scope

Miser is an OpenAI-compatible chat gateway. It chooses a configured OpenRouter
model from five complexity tiers rather than asking the client to choose for
each turn. It preserves OpenAI request extensions and can relay streamed output.
Client authentication, per-key controls, inline DLP and a bounded quality retry
are integrated with the routing path. Miser does not train models, provide a
shared database, or guarantee quality equivalence across providers.

## Deployment and trust boundaries

```mermaid
flowchart LR
    Client["Client or agent"] -->|"HTTPS"| Proxy["TLS reverse proxy"]
    subgraph Host["Gateway host"]
        Gateway["Miser"]
        PDF["PDF text worker"]
        OCR["OCR worker"]
        NLP["Presidio analyzer"]
        Gateway <-->|"Inline PDF, extracted text"| PDF
        Gateway <-->|"Inline PDF, recognized text"| OCR
        Gateway <-->|"Selected text, entity spans"| NLP
    end
    Proxy -->|"HTTP on private listener"| Gateway
    Gateway -->|"Authorized completion request"| Router["OpenRouter"]
    Gateway <-->|"Optional classification"| Classifier["Jev or configured LLM endpoint"]
    Gateway -.->|"Optional finding metadata"| Audit["Sentiel"]
```

The client sends a gateway bearer key. Miser does not send gateway or upstream
credentials to local DLP workers. The OCR worker has no network access in the supplied
systemd configuration. Sentiel delivery is asynchronous and does not gate
inference. See the [request sequence](./ARCHITECTURE.md#request-routing) for
when inspection runs and [DLP](./DLP.md) for what it covers.

The shipped systemd unit and container run as non-root. Deploy behind a reverse
proxy for TLS and restrict access to the listener. See [Security](./SECURITY.md)
and [Operations](./OPERATIONS.md) for deployment controls and state directories.

## Components

| Component | Responsibility |
|---|---|
| `miser-gateway` | Axum HTTP server, key management, quotas and usage reporting, cache, sessions, admin APIs and metrics |
| `miser-types` | Request, content, routing, classifier and DLP data contracts |
| `miser-classifier` | Overrides, local heuristics, Jev, OpenAI-compatible classifiers, and the optional verification cascade |
| `miser-policy` | Tier floors, configured route selection and deterministic quality checks |
| `miser-provider` | Reusable OpenRouter HTTP client, provider preferences and response-header filtering |
| `miser-dlp` | Text detectors, policy action precedence, redaction and SSE inspection |
| `miser-evals` | Classification and DLP corpus evaluation, simulator, and offline checks of supplied completions |

## Routing and availability

Jev is the shipped default classifier. The explicit `@route:` override takes
precedence at classification time; session and policy floors can still raise the
effective tier. The classifier can fall back to the heuristic on unavailability.
Hybrid mode instead tries the heuristic first, then races enabled local and
cloud classifiers only when confidence is below threshold.

Fixed routing uses the configured model per tier. Optional catalog mode can
refresh a snapshot and fail over after repeated upstream failures; pinning is
separate from provider preferences such as `sort = "price"`. Two tiers can share
a model. Neither routing mode proves a selected model is optimal or cheapest
in total billed usage. See [Architecture](./ARCHITECTURE.md) for the complete
request sequence and [Routing](./ROUTING.md) for decision details.

The quality gate runs only on successful non-streaming responses. It uses a
configured Jev judge when available, with deterministic checks as the fallback,
and can retry at most one tier higher subject to authorization and budgets.
The readiness endpoint reports local route configuration; it does not probe
OpenRouter or Jev.

## State and scaling

The gateway does not write request or completion bodies to a prompt store.
Response caches and session continuity are in memory. Credentials are stored as
hashes in a local key store; usage and audit metadata are written to local files.
Catalog pins can be persisted; failover is in memory. DLP configuration updates
are live but not written back to TOML, and Sentiel can optionally spool finding
metadata locally. Persist the state directory for redeployments.

Replicas can share configuration but do not share rate limits, budget counters,
caches, sessions or live policy changes. Distribute keys and configuration
explicitly and enforce any global budget outside the gateway.

## Verification and evaluation

The [verification workflow](../.github/workflows/verify.yml) checks formatting,
lints, builds, tests and classifier corpus floors. Scheduled or manually
triggered jobs add model checking, mutation testing and a live Jev contract
check. The [deployment workflow](../.github/workflows/deploy.yml) separately
runs security scans and builds the release binary on the target host.

[Evaluation Methodology](./EVALUATION.md), [Benchmarks](./BENCHMARKS.md) and
[Quality](./QUALITY.md) record workloads, results and caveats. Classifier
accuracy does not establish the cost or quality of routed completions.
