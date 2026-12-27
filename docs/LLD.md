# Low-Level Design

See [High-Level Design](./HLD.md) for component boundaries and
[Architecture](./ARCHITECTURE.md) for the operator-facing request lifecycle.

## Workspace

Arrows point from a crate to its direct workspace dependencies. External
libraries and optional workers are not shown.

```mermaid
flowchart TD
    Gateway["miser-gateway"] --> Classifier["miser-classifier"]
    Gateway --> Policy["miser-policy"]
    Gateway --> Provider["miser-provider"]
    Gateway --> DLP["miser-dlp"]
    Gateway --> Types["miser-types"]
    Evals["miser-evals"] --> Classifier
    Evals --> DLP
    Evals --> Types
    Policy --> Types
    Classifier --> Types
    DLP --> Types
```

See [`config/`](../config/) for shipped configuration, [`deploy/`](../deploy/)
for systemd units, and [`evals/`](../evals/) and [`scripts/`](../scripts/) for
corpora and benchmark runners. The original TypeScript prototype is under
[`prototypes/typescript/`](../prototypes/typescript/).

## Data contracts

`ChatCompletionRequest` requires `model` and `messages`. It preserves unknown
fields via its flattened `extra` map when parsing. The gateway filters top-level
extensions before using the request. Its `model` is a client label:
the gateway replaces it on a miss independently of which label was supplied.
A configured `max_tokens` fills a missing limit and clamps either client limit
field. When neither the route nor the client supplies a limit, Miser sends 512.
The route's `temperature` only fills an omitted client value.

`ClassificationResult` includes an ordered `ComplexityTier`, confidence,
classifier name, reasons, latency, task, and optional risk/privacy and Jev
metadata. A `TierModelRouteConfig` supplies the model, optional output token
ceiling, and optional temperature default. The gateway can substitute a catalog
model without changing those settings. An override is a classifier decision, not a means
to bypass session, quota, or policy controls.

`ApiKey` records an id, owner, client label, SHA-256 hash, creation time,
active state, optional expiration, optional allowed-tier list, optional RPM and
monthly budget, and an optional DLP policy name. The key store is the JSON
object `{"keys": [...]}`. An empty tier allowlist permits all tiers. See
[Authentication](./AUTH.md) for key-store paths and admin API examples.

## Gateway handler and controls

**Identity:** Completions and model discovery always require a client or admin
key. The gateway checks credentials before reading request bodies or acquiring
an application concurrency permit. See the [authentication guide](./AUTH.md)
for operator routes, health checks, and failure throttling.

**Policy consistency:** Resolve the DLP policy from the authenticated key or
default and use one engine generation for the request. Treat a cache hit as a
miss if its producing tier is not authorized for the key.

**Accounting:** Reserve estimated budget for each upstream attempt and settle
it from the result. Rejected attempts are refunded. Usage reports aggregate
provider-reported usage across attempts, including a quality retry. See the
[runbook](./OPERATIONS.md#api-key-store) for budget limitations and the
[request sequence](./ARCHITECTURE.md#request-routing) for ordering.

Client errors include 401 for an invalid or missing required credential, 403
for inactive or expired keys and disallowed tiers, 429 for RPM exhaustion,
402 for exhausted budgets, and 408 for gateway request timeouts. DLP has its
own structured errors; see [DLP errors](./DLP.md#10-errors-and-headers).

## Cache and session internals

The exact cache stores response bytes, status, safe headers, producing tier,
and insertion time. Its key includes the entire request, including `model`,
`user`, and `seed`. Capacity eviction uses insertion time, not last
access; the TTL is five minutes. The semantic cache is optional and off by
default; its candidates are scoped by authenticated key and request context.
Both caches include policy name and generation in their scope when DLP is on.

The session tracker stores the highest tier retained for the key and session
identity; the effective tier is recorded for uncached requests after the tier
allowlist check. Exact and semantic hits do not run session or classifier logic.

## Classifier and quality internals

The classifier starts with the latest-user `@route:<tier>` directive and a
local weighted-pattern/context result. Normal dispatch depends on the configured
mode. Jev asks typed questions for task and tier in the same evaluation request.
Hybrid mode accepts a sufficiently confident heuristic result without racing
LLMs. Otherwise it races the enabled classifier endpoints, preferring the first
result that meets the confidence threshold and keeping the heuristic if both
fail. The optional cascade can verify uncertain non-Jev decisions; see
[Routing](./ROUTING.md) for behavior on disagreement or unavailability.

`PolicyEngine::effective_tier` takes the maximum of the classified tier and
applicable capability floors. These are tier rules, not runtime checks of each
model's vision, tool, or JSON capability. `escalated_tier` provides the next tier
for a bounded non-streaming quality retry, if one exists. The gateway applies
tier authorization to the retry, resolves the catalog/fixed model for that tier,
and retains the better result when a successful retry improves the score.

The configured Jev judge uses a typed `score` question. Five-level probabilities
are converted to 0–1 by dividing the weighted mean of the 0–4 indices by four;
a supported explicit score can also be parsed. Deterministic checks are used
when a judge score is unavailable. The response reports `x-miser-judge: degraded`
in that case, not a passing remote verdict. Tool-only responses are not sent to
the judge. Semantic cache hits that require remote equivalence are not served
without a positive verdict.

## Provider adapter

The adapter builds a reusable `reqwest` client with Rustls. The gateway derives
its upstream HTTP timeout from `request_timeout_ms`. Only the operator sets
upstream `provider` preferences; rewriting replaces the whole object. Response
forwarding copies only allowlisted upstream headers, not cookies or hop-by-hop headers.

## Shipped fixed routes

| Tier | OpenRouter model | Default and ceiling `max_tokens` |
|---|---|---:|
| Trivial | `mistralai/mistral-nemo` | 256 |
| Simple | `qwen/qwen3-30b-a3b-instruct-2507` | 768 |
| Standard | `openai/gpt-4.1-mini` | 1536 |
| Hard | `z-ai/glm-5.3` | 8192 |
| Reasoning | `z-ai/glm-5.3` | 8192 |

[Shipped config](../config/miser.toml) is authoritative for model IDs and settings;
[Benchmarks](./BENCHMARKS.md) and [Quality](./QUALITY.md) record historical runs
that used other combinations.
