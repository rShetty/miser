# Runtime architecture and routing behavior

Miser is an OpenAI-compatible HTTP gateway for chat completions. It forwards
[reviewed request fields](./OPERATIONS.md#request-extensions), replaces the
requested model with its selected route, and sends the request to OpenRouter.
See [Routing](./ROUTING.md) for classifier behavior, [Authentication](./AUTH.md)
for access controls, and [DLP](./DLP.md)
for what can be scanned before data leaves the gateway.

## Request routing

```mermaid
sequenceDiagram
    participant Client
    participant Miser
    participant Cache
    participant Classifier
    participant OpenRouter
    Client->>Miser: Submit chat completion
    Miser->>Miser: Authenticate and check quotas
    Miser->>Miser: Snapshot policy and inspect enabled DLP inputs
    alt Input or authorization rejected
        Miser-->>Client: Reject before provider forwarding
    else Request allowed
        Miser->>Cache: Look for an exact or semantic hit
        Cache-->>Miser: Candidate response or miss
        alt Cached answer is eligible for the key
            Miser->>Miser: Apply output DLP if configured
            Miser-->>Client: Cache hit or DLP error
        else No eligible cached answer
            Miser->>Classifier: Classify or resolve an override
            Classifier-->>Miser: Proposed tier and task
            Miser->>Miser: Apply floors and authorize the selected tier
            alt Tier is not allowed
                Miser-->>Client: Reject before generation
            else Tier is allowed
                Miser->>OpenRouter: Forward with the selected model
                OpenRouter-->>Miser: Response or SSE stream
                Miser->>Miser: Apply output DLP as policy requires
                opt Non-streaming quality retry is eligible
                    Miser->>OpenRouter: Try one higher authorized tier
                    OpenRouter-->>Miser: Retry response
                    Miser->>Miser: Apply output DLP to the retry
                end
                Miser-->>Client: Completion, stream, or error
            end
        end
    end
```

The floors depend on session continuity and request capabilities: for example,
non-empty tools can require Standard, and agentic work can require Hard.
The shipped fixed mode uses `[tiers.*].model`; catalog mode can substitute
the tier's active pin. Tier `max_tokens`, when set, is both the default and the
output ceiling. `temperature` is only a default. Streamed results skip the
quality gate, but output DLP may still buffer them. See
[inline PDF inspection](./DLP.md#inline-pdf-attachments)
for how attachment checks differ from upstream parsing.

Fresh successful completions include `x-miser-tier`, `x-miser-model`,
`x-miser-classifier` and `x-miser-confidence`. Cache hits use `x-miser-cache`
(`hit-exact` or `hit-semantic`); they do not perform fresh classification.

## Cache behavior

The exact cache uses the whole request body, including generation options,
`model`, `user`, `seed`, tools, and message history. Exact entries can be
reused across keys with compatible tier and DLP policies. If DLP is on, both
caches are scoped to the policy and generation. Successful non-streaming
responses are cached for up to five minutes, subject to capacity; streaming
responses are not cached.

The optional semantic cache also checks the API-key scope and exact request
context; only the final plain-text user message may vary.
With a Jev judge, a candidate needs a positive answer-equivalence verdict;
without one, only whitespace-equivalent last user text can hit. Streaming,
structured-output and tool requests (including tool history) are excluded.

## Session continuity

Sessions are in memory and scoped to the API key. A non-empty `user` field is
used as the session identity; otherwise Miser uses a hash of the first user
message. Set `user` to a stable conversation identifier if your client can do
so, rather than reusing it across unrelated conversations.

The recorded tier acts as a floor for subsequent misses while the session is
tracked. It can make a trivial follow-up more expensive. Cache hits bypass
session routing; expiry, eviction, and restarts discard the remembered tier.
The shipped TTL is 30 minutes. Set `[session] enabled = false` to disable it.

## Catalog routing

Catalog routing is opt-in (`routing.mode = "catalog"`). Startup loads a saved
snapshot or seeds pins from `[tiers.*].model`; it only fetches at startup when
`refresh_on_start = true`. An explicit `POST /admin/catalog/refresh` fetches
OpenRouter's catalog, groups models with usable pricing into input-price bands,
and filters pin candidates for text output, context length, tool support, and
configured free-model or model-prefix restrictions. Price bands are a routing
heuristic, not a model-quality guarantee.

A refresh retains an eligible current pin unless a candidate meets
`switch_saving_ratio` (25% savings by default). An invalid or unavailable pin
can be replaced without that saving. The snapshot is written to
`routing.cache_path` (`catalog/models.json` in the shipped config), overridable
by `MISER_CATALOG_FILE`. The gateway needs write access to that directory.
Repeated 5xx, 429, or transport failures (default 3) can promote a tier's next
eligible candidate for later requests. That in-memory failover is cleared by
restart or refresh; a success does not move it back. See the
[setup guide](./SETUP.md#3c-catalog-routing-model-selection) for admin commands.

## Classifier modes

- `jev` (shipped default): TypeSafe System One evaluates tier and task in one
  call. The local heuristic is the availability fallback.
- `heuristic`: uses local keyword patterns and request context, without an
  external classifier unless the optional Jev verification stage is enabled.
- `local_llm` / `cloud_llm`: use the corresponding OpenAI-compatible endpoint,
  falling back to the heuristic on failure.
- `hybrid`: starts with the heuristic; below the confidence threshold, races
  the enabled local and cloud classifiers. Optional Jev verification can
  run after the mode has decided.
