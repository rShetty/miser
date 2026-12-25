# DLP redaction vault and restore (design decision)

Status: design only; not enabled in the current gateway.

## Problem

DLP replaces matched spans with `[REDACTED:<rule>]`. That is correct for
prompts and final answers, but agentic tool calls sometimes need the original
value after the model has decided what to do with it (for example, an email
address passed to a send tool). Irreversible redaction breaks those loops.

Restoring values naively would turn the DLP layer into a secret store and risk
leaking raw values through caches, logs, retries, and cross-request reuse.

## Threat model and invariants

1. Raw matched values never enter logs, metrics, errors, cache entries,
   Sentiel events, or admin responses.
2. A vault entry is scoped to one authenticated request/response exchange and
   one policy generation. It is never shared between tenants or reused after
   the exchange ends.
3. Restore is opt-in per policy and only on explicitly marked tool-call
   arguments or response fields. Restoring ordinary message content is not
   supported in v1 of the vault.
4. Only the gateway process holds raw values in memory. There is no persistent
   vault in the initial design.
5. A missing, expired, or mismatched placeholder fails closed (the tool call is
   rejected); it never forwards a placeholder or the wrong value.

## Proposed flow

1. On input scan, for redact matches under a policy with `restore = true`, the
   engine assigns an opaque per-exchange token `MZ_VAULT_<id>` rather than the
   user-visible `[REDACTED:rule]` placeholder, and stores
   `token -> (original bytes, rule, field path)` in an in-memory map owned by
   the request context.
2. The upstream model sees only opaque tokens. The model may echo a token in a
   tool call argument.
3. Before dispatching a tool-call response (or before returning to a trusted
   internal caller when `restore_field` matches), the gateway replaces only
   tokens present in the current exchange vault. Unknown tokens are left as-is
   and can trigger a fail-closed rejection if the policy requires restore.
4. The vault is dropped when the exchange finishes or after `vault_ttl_ms`
   (default 5 minutes), whichever comes first. A bounded capacity per exchange
   prevents memory amplification.

## What is intentionally not built

- Persisted or cross-request vaults; these recreate the secret-storage problem
  DLP is meant to avoid.
- Restoring values into cached responses; cache entries remain sanitized.
- Restoring values into Sentiel events or logs.

## Acceptance criteria for implementation

- A request with `restore = true` gets opaque tokens, a tool call containing a
  valid token restores exactly once, and a second exchange cannot restore the
  same token.
- Raw values are absent from logs, cache, metrics, errors, and Sentiel events
  in tests with restore enabled.
- Expired or unknown tokens fail closed and are never forwarded as literal
  placeholders.
- Capacity and TTL tests prove memory is bounded and no vault state survives
  an exchange.
- Admin status reports whether vault support is enabled and the active TTL, never token values.
