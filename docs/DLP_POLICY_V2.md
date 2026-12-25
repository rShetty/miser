# DLP policy model v2 (design decision)

Status: design accepted for future implementation; v1 remains the shipped model.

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

Every policy has one immutable generation ID derived from canonical JSON.
Policies are evaluated independently and their verdicts are merged by
precedence (`block > redact > tag > allow`). A field can match multiple
policies; redaction placeholders carry the policy-qualified rule name only when
a policy opts in, so existing single-policy output stays compatible.

### Destinations

Destinations are resolved by the gateway before scanning:

- `external` — any remote provider endpoint.
- `internal` — operator-marked local/self-hosted endpoints.
- `cache` — a cache-hit response re-scan.
- `admin-simulate` — dry-run simulator.

Unknown destinations are treated as `external` (fail-closed).

### Shadow evaluation

`mode = "monitor"` on a policy records findings, metrics, and (when configured)
Sentiel events for that policy while the enforcing policy still decides the
verdict. Shadow findings carry `enforced = false` in events and a distinct
`miser_dlp_shadow_findings_total` metric. This lets operators tune a policy
against production traffic before promoting it.

### Compatibility and migration

1. Load v1 `[dlp]` config into an equivalent v2 policy named `default`, with
   `mode` copied from `[dlp].mode` and one route per existing policy.
2. Keep `default_policy` as a compatibility alias for the policy used when a
   key has no explicit policy.
3. Admin API returns both the normalized v2 view and the original v1 shape
   until the next major version.
4. Validation rejects ambiguous combinations (for example, duplicate route
   directions with overlapping destinations) rather than silently picking one.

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
