# Runtime architecture and routing behavior

Miser is an OpenAI-compatible HTTP gateway for chat completions. It preserves
extension fields in requests, replaces the requested model with its selected
route, and forwards to OpenRouter. See [Routing](./ROUTING.md) for classifier
behavior, [Authentication](./AUTH.md) for access controls, and [DLP](./DLP.md)
for what can be scanned before data leaves the gateway.

## Request routing

1. Parse the chat request, authenticate, and check the key's quotas. If DLP is
   enabled, snapshot the effective policy and scan input before either cache
   lookup or classifier calls.
2. Look for a permitted exact or semantic cache hit. A hit bypasses classification
   and upstream generation; its producing tier must be allowed for the key and
   cached output is checked by the active DLP policy.
3. On a miss, classify the request. Apply session continuity and capability
   floors: Standard for low confidence, non-empty tools or structured output;
   Hard for agentic tasks or tool history; Reasoning for reasoning tasks.
4. Authorize the effective tier and select its model. The shipped fixed mode
   uses `[tiers.*].model`; catalog mode can substitute the tier's active pin.
   Tier `max_tokens` and `temperature` are defaults, not ceilings on values
   supplied by a client.
5. Forward the request and process the response. A successful non-streaming
   response can be checked for quality and retried at most once at the next
   permitted tier. Streamed results skip the quality gate; DLP output policies
   can delay streaming to inspect the response before delivery.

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
