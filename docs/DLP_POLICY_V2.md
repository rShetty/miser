# DLP policy model v2 (design decision)

Status: implemented. Existing v1 policies remain valid and keep their
request/response verdicts and events unless an operator opts into v2 settings.

## Problem

The v1 model attaches one `mode` to the whole DLP engine and one
`(direction, on_match, rules)` bundle to each policy. That is enough for one
trust domain, but it cannot express:

- one policy enforced while another is only observed (shadow mode) at the same
  time;
- a separate policy for inbound prompts and outbound completions within one
  business policy, without duplicating rule sets;
- destination-aware behavior (for example, stricter rules for external
  providers than for a local model endpoint);
- previewing a candidate policy on real traffic before switching it to enforce.

Changing rules, enforcement mode, and direction together also makes rollback
and review harder than it needs to be.

## Proposed model

```toml
[dlp.policies.support]
enabled = true
mode = "enforce"              # off | monitor | enforce, per policy
on_match = "redact"           # default action when a rule omits action
rules = ["email", "ssn", "api_key"]

[[dlp.policies.support.route]]
direction = "input"           # input | output | both
action = "block"              # default action for matches on this route
destinations = ["external"]   # optional; omit means all destinations
```

Each configuration generation records a SHA-256 hash in admin history.
`policy_metadata` reports the hash and effective routes of each policy. The
key's selected policy governs the request; named shadow policies inspect it
independently without changing its verdict. Within the governing policy,
matching rules merge by `block > redact > tag > allow`. Set
`qualify_redactions = true` to include the policy name in its placeholders.

### Destinations

Destinations are resolved by the gateway before scanning:

- `external` — any remote provider endpoint.
- `internal` — a completion provider explicitly marked
  `[dlp] provider_destination = "internal"`. Only use it for endpoints you
  trust as internal; the hostname is not used to grant that classification.
- `cache` — a cache-hit response re-scan.
- `admin-simulate` — dry-run simulator.

Unmarked completion providers and network classifiers are external. An
external classifier sees a separately inspected copy if the completion
provider is internal. The remote quality judge is not used on internal
completion traffic. Cache-bound output is inspected at the cache destination
before storage, as well as on cache hits.

### Shadow evaluation

Set `shadow_policies = ["candidate"]` on the governing policy and configure
`candidate` with `mode = "monitor"`. Shadow findings carry `enforced = false`
in Sentiel events and a distinct `miser_dlp_shadow_findings_total` metric.
They never change the governing policy's verdict. For streams with only
shadow output rules, inspection is best-effort on the completed body up to
its size limit; such a policy does not slow down or reject the client stream.

### Compatibility and migration

1. Keep existing policy names, rules, directions, and `default_policy`.
   The gateway treats each v1 policy as one route and inherits `[dlp].mode`
   unless that policy sets `mode` explicitly.
2. Add `[[dlp.policies.<name>.route]]` entries when the same policy needs
   separate directions or destinations. A rule's explicit `action` still wins
   over the route's default action.
3. The admin API retains the original `policies` configuration and adds
   `policy_metadata` for the effective mode and routes.
4. Validation rejects overlapping routes and ambiguous shadow references.

## Non-goals

- Distributed policy databases or pull-based control planes; the admin API and
  local file reload remain the source of truth for now.
- Per-request policy overrides from untrusted request headers.

## Acceptance criteria for implementation

- Existing v1 configs produce byte-identical verdicts and events.
- Two policies can enforce and monitor simultaneously, with precedence applied
  across both.
- Destination-aware tests prove external providers are stricter than internal
  endpoints.
- Config generations are hash-addressed and listed in admin history for
  rollback.
- Property tests prove verdict merge is commutative and associative on action
  precedence.
