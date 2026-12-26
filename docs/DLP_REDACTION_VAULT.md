# DLP redaction vault and restore

DLP normally replaces matched text with `[REDACTED:<rule>]` irreversibly.
Keep that default unless a trusted caller needs an original value in a tool
argument returned by the model. The gateway does not dispatch tools.

## Enable restoration for a trusted API key

Attach a restore table to an enforcing DLP policy with input redaction rules:

```toml
[dlp.policies.standard.restore]
trusted_key_ids = ["internal-automation"]
fields = ["/choices/0/message/tool_calls/0/function/arguments/address"]
ttl_ms = 300000
capacity = 32
```

`trusted_key_ids` lists authenticated gateway key **IDs**, not bearer tokens.
The calling key must also resolve to the policy containing this table. Other
callers continue to get irreversible input redaction. Use a dedicated key for
callers that need restoration; never allowlist an anonymous or public caller.

`fields` is a list of exact JSON Pointers. In a standard completion, start with
`/choices/<index>/message/tool_calls/<index>/function/arguments`; legacy
`/choices/<index>/message/function_call/arguments` is also accepted. To select a
nested argument, append its property name or array index. For example, a
selector ending in `/arguments/recipients/0/address` selects the first
recipient's address. Escape `~` as `~0` and `/` as `~1` in property names. There
are no wildcard selectors. Selectors name argument fields, not tool names:
the trusted caller must independently verify the tool name and authorize any
action it takes.

`ttl_ms` is the exchange lifetime in milliseconds (default `300000`, five
minutes), and `capacity` is the maximum number of redacted spans retained per
exchange (default `32`). Both are positive. The gateway's input scan limit
also bounds the total matched text that can be retained. Use non-streaming
requests for restoration.

## What the gateway returns

For a trusted request, each input span to be redacted gets a random opaque
`MZ_VAULT_…` token instead of the original matched text. Restoring a value
requires the model to return that complete token as a string value at one of
the configured pointers. Canonical JSON-string arguments are decoded first;
structured object and array arguments are supported as well. The gateway does
not restore tokens embedded in larger strings, used as JSON keys, or placed in
message content, reasoning, tool names, or other response fields.

The gateway scans the model response before restoration and does not override
an output policy decision. An unknown, expired, duplicated, misplaced, or
otherwise invalid token fails the exchange without delivering the provider
response or partially restoring any values. A capacity failure rejects the
request instead of forwarding a partial redaction. A valid token can be used
only once and only in the exchange that issued it. A response need not return
all of its issued tokens.

## Data lifetime and isolation

The vault is private to the request and lives in gateway memory only. The
original matched values are not sent upstream. Unused entries are discarded
when the request finishes; expiration prevents further issuance or restoration
and ends a pending vault-backed exchange. The gateway does not persist vault
entries or put restored values in caches, judge calls, logs, metrics, Sentiel
events, or admin responses. Configuration and administrative status may expose
whether restoration is configured and its limits, but never the vault's tokens
or values.

The authenticated recipient is the only intended destination for a restored
value. The caller must keep that value out of its own logs and must not submit
a restored tool argument to a model as a substitute for applying a suitable DLP
policy to the next request.
