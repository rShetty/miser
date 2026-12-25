# Low-Level Design

See [High-Level Design](./HLD.md) for component boundaries and
[Architecture](./ARCHITECTURE.md) for the operator-facing request lifecycle.

## Workspace

```text
crates/
  miser-types/         serde request, configuration, and result types
  miser-classifier/    override, heuristic, Jev, and LLM classifiers
  miser-policy/        tier selection, floors, and quality scoring
  miser-provider/      OpenRouter HTTP adapter
  miser-gateway/       Axum binary, auth, accounting, DLP runtime, cache
  miser-dlp/           detector, policy, redaction, and SSE engine
  miser-evals/         corpus evaluator and offline simulators
config/                shipped configuration and env example
deploy/                hardened systemd unit
evals/                 versioned labeled cases
scripts/               benchmark and integration runners
prototypes/typescript/ original Bun/TypeScript prototype
```

## Data contracts

`ChatCompletionRequest` requires `model` and `messages`. It preserves unknown
fields via its flattened `extra` map. The request's `model` is a client label:
the gateway replaces it on a miss independently of which label was supplied.
The route's defaults fill `max_tokens` and `temperature` only if not supplied
by the client.

`ClassificationResult` includes an ordered `ComplexityTier`, confidence,
classifier name, reasons, latency, task, and optional risk/privacy and Jev
metadata. A `TierModelRouteConfig` supplies the model and optional request
parameter defaults. The gateway may substitute a catalog model independently
of that route configuration. An override is a classifier decision, not a means
to bypass session, quota, or policy controls.

`ApiKey` records an id, owner, client label, SHA-256 hash, creation time,
active state, optional expiration, optional allowed-tier list, optional RPM and
monthly budget, and an optional DLP policy name. The key store is the JSON
object `{"keys": [...]}`. An empty tier allowlist permits all tiers. See
[Authentication](./AUTH.md) for key-store paths and admin API examples.

## Gateway handler and controls

1. Parse the request and establish gateway identity. Chat completions permit
   anonymous use only when neither an admin secret nor any client key is
   configured. The shared admin secret can be used for operator smoke tests.
   The `/v1/models` handler does not apply this check.
2. Enforce rate and budget checks. Resolve DLP policy from the authenticated
   key or default and scan input using one engine generation for the request.
3. Check the response caches. An entry's producing tier must be authorized.
   A disallowed cached tier is treated as a miss. Re-scan hit bodies under
   output DLP before returning them.
4. Classify the miss, apply session continuity and policy floors, authorize
   the effective tier, then select the upstream model and request defaults.
5. Reserve estimated budget for the upstream attempt, forward, and settle the
   reservation from the result. Rejected attempts are refunded. Usage reports
   aggregate provider-reported usage across attempts, including a quality retry.
   See the [runbook](./OPERATIONS.md#api-key-store) for budget limitations.
6. Inspect successful output for DLP where required, then apply the eligible
   non-streaming quality path. Deliver the response and cache eligible
   non-streaming results. Streaming skips the quality gate.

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
when a judge score is unavailable. Tool-only responses are not sent to the judge
as if they were empty prose answers.

## Provider adapter

The adapter builds a reusable `reqwest` client with Rustls. The gateway derives
its upstream HTTP timeout from `request_timeout_ms`. Request rewriting preserves
extension fields and merges configured `provider` preferences, letting operator
values take precedence on the same preference key. Response forwarding copies
only allowlisted upstream headers, not cookies or hop-by-hop headers.

## Shipped fixed routes

| Tier | OpenRouter model | Default `max_tokens` |
|---|---|---:|
| Trivial | `mistralai/mistral-nemo` | 256 |
| Simple | `qwen/qwen3-30b-a3b-instruct-2507` | 768 |
| Standard | `openai/gpt-4.1-mini` | 1536 |
| Hard | `z-ai/glm-5.3` | 8192 |
| Reasoning | `z-ai/glm-5.3` | 8192 |

[Shipped config](../config/miser.toml) is authoritative for model IDs and settings;
[Benchmarks](./BENCHMARKS.md) and [Quality](./QUALITY.md) record historical runs
that used other combinations.
