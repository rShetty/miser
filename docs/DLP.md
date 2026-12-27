# Data-Loss Prevention (DLP)

This document is the exhaustive reference for Miser's inline DLP subsystem:
what is scanned, how decisions are made, configuration, admin APIs, Sentiel
integration, streaming behavior, observability, testing, formal verification,
and operational guidance.

DLP Phase 1 (PR #96) introduced the engine and gateway integration. Phase 2
(PR #98) added streaming scans and audit delivery; Phase 3 (PR #99) added
allowlists and policy simulation. This guide also covers per-policy modes and
shadows (PR #143), optional Presidio analysis (PR #144), and the Lean model.

---

## 1. Goals and non-goals

**Goals**

- Detect sensitive values in supported input fields before the classifier,
  cache lookup, or upstream forwarding, and enforce the configured action.
- Inspect successful model output under output policies, including supported
  fields split across SSE delta chunks.
- Avoid including raw findings in gateway DLP logs, metrics, error bodies,
  or audit events. Cached output reflects the policy: `allow`, `tag`, and
  monitor mode can retain unchanged bodies.
- Enforce built-in rules inline without another service. Presidio is an
  opt-in local analyzer; Sentiel is an optional asynchronous audit sink.

**Non-goals in the current implementation**

- Exhaustive PII detection. Built-in rules use patterns and validators;
  optional Presidio and contextual detectors cover specific formats and
  languages, not arbitrary sensitive text.
- Binary / non-text payload scanning. Only JSON string fields listed in §4 are
  scanned.
- Streaming output at zero added latency. Output DLP on streams buffers until
  the upstream finishes; see §5 for the tradeoff.
- Hot-reloading the Sentiel sink endpoint/token. Sentiel settings are
  startup-only; hot reload replaces the enforcement engine.
- A DLP policy authoring UI or Sentiel distributed policy store.

---

## 2. Request lifecycle

```
HTTP request
  │
  ├─ auth key → resolve DLP policy (key.dlp_policy or dlp.default_policy)
  ├─ snapshot DLP engine generation for the whole request
  ├─ quota / request validation
  │
  ├─ INPUT DLP scan  (before cache lookup, classification, upstream)
  │     block   → 403 dlp_blocked (no cache/classifier/upstream calls)
  │     redact  → mutate request, continue
  │     tag/allow → continue logged/tagged
  │     findings → metrics + structured log (rule counts only) + Sentiel event
  │
  ├─ exact/semantic cache lookup
  │     hit → apply the effective OUTPUT DLP policy to the cached body
  │
  ├─ classifier / routing / provider forward
  │
  ├─ OUTPUT DLP scan (non-streaming JSON)
  │     block → 403 dlp_blocked_output
  │     redact → mutate response, cache only the sanitized body
  │     findings → metrics + Sentiel event
  │
  ├─ OUTPUT DLP scan (default buffered path for an applicable governing policy)
  │     buffer upstream → reassemble logical fields → scan
  │     block → 403 dlp_blocked_output before headers/SSE bytes
  │     redact/tag → replay sanitized SSE frames
  │
  └─ response (`x-miser-dlp` header when DLP is enabled)
```

The engine snapshot is taken once per request, so a concurrent admin policy
reload cannot mix input and output policy generations.

---

## 3. Modes, actions, verdicts

### Modes

`[dlp].mode` is the default. A governing policy can override it with its own
`mode`. Its `shadow_policies` run independently in monitor mode; their findings
never affect the governing action or response verdict.

| Mode | Scan | Mutate | Block | Findings/counts/events | `x-miser-dlp` |
|---|---|---|---|---|---|
| `off` | no | no | no | no | absent |
| `monitor` | yes | no | no | yes (action reported as `tag`) | `tagged` when findings, else `clean` |
| `enforce` | yes | per rule action | per rule action | yes | per verdict below |

### Rule actions

Precedence is total and deterministic: **`block` > `redact` > `tag` > `allow`**.
The overall action for a field is the highest-ranked matched rule action (in
`monitor` mode every matched rule reports `tag`, regardless of its configured
action).

- `allow`: content is unchanged. The match is still a finding; because
  findings exist, the gateway verdict is `tagged` and an event is emitted. Use
  a policy `allowlist` (not a rule with action `allow`) when a match must be
  suppressed completely.
- `tag`: content unchanged, finding reported, verdict `tagged`.
- `redact`: matched spans are replaced with `[REDACTED:<rule-name>]`. Only
  possible in `enforce` mode. Overlapping redact spans are merged into their
  union, labeled with the first rule in the sorted overlap.
- `block`: request/response rejected. Only possible in `enforce` mode.

**Severity is triage metadata, not an enforcement control.** Each rule's
`severity` (`low|medium|high|critical`, default `medium`) is recorded on its
finding and the highest finding severity becomes the Sentiel event `severity`.
It does not change action precedence or the verdict: a `low` rule configured
as `block` still blocks, and a `critical` rule configured as `tag` only tags.
- To suppress its findings, remove the rule or use a policy `allowlist` entry.
  Use `allow` to retain findings while leaving the content unchanged.

### `x-miser-dlp` verdict header

`clean`, `tagged`, `redacted`, `blocked`, or `pending` (bounded streaming).
Monitor-mode large input can also report `queued` or `skipped` when an input
scan was deferred or the overflow queue was full. A synchronous finding or a
pending bounded stream can take precedence. The header is omitted when DLP
is off for the effective policy. `clean` is not proof that no PII was found or
that the analyzer was available: a shadow finding does not change the verdict.
Blocked responses carry `blocked`.

### Scanning order and limits

- `max_scan_bytes` (default 1,048,576) counts bytes of scanned field text per
  request/response. Exceeding it returns `413 dlp_scan_limit_exceeded`
  (fail-closed).
- In addition to the byte cap, each scanned policy has bounded work:
  1,024 base64 candidates, 256 KiB estimated decoded bytes, 64 MiB of rule-bytes
  (text bytes × rules on full rule scans), and 4,096 retained match candidates.
  Enforce mode returns `413 dlp_scan_limit_exceeded` for exhausted work budgets;
  monitor mode records an inspection-limit finding.
- Policies with experimental contextual rules can set `max_context_bytes` to
  an integer from 1 to 1,048,576 (1 MiB). The default remains 65,536 (64 KiB).
  It counts aggregate UTF-8 bytes across all fields scored by that policy,
  including additional zero-width-stripped and decoded views when needed. The
  scanner inspects complete fields, never just the beginning or end. The
  global `max_scan_bytes`, other work limits, and local NLP analyzer limits
  still apply independently.
- The gateway runs DLP inspection on a fixed number of blocking worker slots
  with a four-second deadline. When required work cannot run, it returns
  `503 dlp_scan_unavailable` before forwarding, or terminates a bounded stream
  before releasing unchecked bytes. Monitor-only work can be skipped and is
  counted in `miser_dlp_scan_unavailable_total`.
- `direction` per policy: `input`, `output`, or `both`.
- A policy with no rules produces no findings. A custom rule with neither a
  built-in detector name nor an explicit pattern is rejected at configuration time.

For example, to scan up to 256 KiB of contextual input and use a separate
queue for original input text over 64 KiB:

```toml
[dlp.policies.long_context]
mode = "enforce"
direction = "input"
on_match = "redact"
experimental_pii = true
max_context_bytes = 262144
input_overflow_threshold_bytes = 65536
rules = ["person_name", "postal_address"]
```

`input_overflow_threshold_bytes` is opt-in, must be smaller than
`max_context_bytes`, and counts original UTF-8 text across request fields.
Normalization, decoding, global scan limits, and local analyzer limits still
apply. Only contextual text in input to the completion provider uses the
queue. Separate scans for external classifiers, PDF attachments, and output
are unchanged.

- **Enforce:** wait for the full scan, applying redactions or blocks before
  forwarding. Queue saturation or deadline expiry returns
  `503 dlp_scan_unavailable`; exceeding the scan budget returns
  `413 dlp_scan_limit_exceeded`. No unchecked enforce-mode input is forwarded.
- **Monitor:** forward unchanged without waiting for the text scan. Correlate
  delayed findings using `x-miser-request-id` and Sentiel; audit events carry
  finding metadata, not matched values. A queued response is not proof that
  scanning completed. Full queues skip monitor scans and report `skipped`.

The in-memory queue holds up to four requests per process (one running, three
waiting). It stores no request bodies on disk. A job waits at most four seconds
for a worker and has four seconds to scan after dispatch. Monitor jobs are
not durable across restarts. `miser_dlp_overflow_total` records queue admission,
saturation, queue timeouts, completed scans, failures and limit hits.

---

## 4. What gets scanned

### Input (`direction = input | both`)

- All message roles: string content, text and refusal parts, reasoning and
  reasoning details, refusal strings, annotations, audio transcripts, and names.
- Modern tool-call and legacy function-call arguments (JSON strings or structured
  values); nested and flat tool declarations, and legacy function declarations.
- Predicted content, response JSON schemas, tool/function selections, stop
  strings, user labels, and metadata that reaches the engine. The gateway
  [drops unsupported request extensions](OPERATIONS.md#request-extensions)
  before DLP; scanning a field in the engine does not enable it at the gateway.
- Unknown content-part shapes: their string values, except the part type tag.
  Recognized image, audio, and file payloads are not decoded or fetched. The
  [opt-in PDF worker](#inline-pdf-attachments) inspects PDF contents separately.

The deterministic scanner and local NLP batch use the same field traversal.

### Inline PDF attachments

Set `pdf_attachments = true` on a policy with input rules and set
`MISER_DLP_PDF_WORKER` to the absolute path of the bundled
`miser-pdf-worker` executable. For a source install, build the worker with
`cargo +1.97.0 build --release --locked -p miser-gateway --features pdf-worker --bin miser-pdf-worker`.
The gateway itself still builds on Rust 1.86. A monitor-only shadow may opt in
independently of its governing policy. For example:

```toml
[dlp.policies.pdf-inspection]
mode = "monitor"
direction = "input"
pdf_attachments = true
rules = ["email", "api_key", "aadhaar_india"]
```

The worker scans inline Chat Completions `type: "file"` parts with standard
base64 `file.file_data` (bare or a base64 data URL). A PDF is recognized by its
`.pdf` filename, MIME, or PDF magic at the start. Findings identify numeric
paths such as `messages[0].content[1].file.pdf.page[0]`. The text worker also
scans form-field values, bookmark titles, structure-tree alternate and actual
text, and extractable annotation appearance text. These use existing indexed
metadata and annotation paths. If an appearance cannot be inspected as text,
a text-only policy treats the PDF as incomplete even when its page text is
readable. OCR policies retain available digital findings and can inspect the
rendered pages. Embedded-file bodies and standalone image/vector content are
not decoded by the text parser. Presidio sees only extracted fields within its
separate batch limits. PDF bytes and extracted text are not written to logs or
audit events.

The gateway scans before cache lookup and provider forwarding. It leaves
allowed parts unchanged. In enforce mode a block match returns `403
dlp_blocked`; a redact match returns `403 dlp_pdf_redaction_unsupported` instead
of rewriting a PDF. An inspection failure in monitor mode emits a metadata-only
`pdf_inspection_failed` finding and continues; a shadow finding cannot change
the governing verdict. Enforced inspection fails closed:

| Condition | HTTP / code |
|---|---|
| Invalid PDF or base64 | `422 dlp_pdf_malformed` |
| Encryption marker present (no password attempted) | `422 dlp_pdf_encrypted` |
| A page has no extractable text or contains an uninspectable annotation appearance under a text-only policy | `422 dlp_pdf_no_text` |
| Recognized URL/file reference or unsupported PDF part | `422 dlp_pdf_unsupported` |
| Size, page, or extraction limit exceeded | `413 dlp_pdf_limit_exceeded` |
| Worker absent, busy, exited, or timed out | `503 dlp_pdf_unavailable` |
| Required Presidio analysis failed | `503 dlp_nlp_unavailable` |

The PDF batch has a separate extracted-text budget of the lower of 256 KiB
and `max_scan_bytes`, outside the ordinary request text budget. The caps are
four attachments per request, 512 KiB decoded per attachment, 1 MiB decoded
per request, 32 pages per PDF, and 4,096 extracted fields per request. Page
and metadata streams share a 4 MiB decoded budget per PDF. Cross-reference,
object, and font-map streams have a 4 MiB per-stream limit. No more
than two extraction batches run concurrently; each batch has a three-second
wall-clock deadline, with CPU limits on Unix and an address-space limit on
Linux. The original HTTP request-body limit still applies.

Miser never fetches URLs or resolves uploaded file IDs for PDF inspection.
Identifiable PDF URLs in supported file/image parts are reported as unsupported;
URLs and opaque file IDs without a PDF hint are not recognized. The text
worker does not recognize visual text: mixed pages with selectable text can
also contain unscanned images. Use an OCR policy when visual text matters.

#### OCR for scanned and mixed PDFs

Set `pdf_ocr = true` alongside `pdf_attachments = true` on an input policy.
The opt-in can be on a governing policy or a monitor shadow. OCR runs in a
separate local process on the Unix socket named by `MISER_DLP_PDF_OCR_SOCKET`.
See the [systemd setup](OPERATIONS.md#optional-pdf-ocr-worker).

```mermaid
sequenceDiagram
    participant Miser
    participant Text as PDF text worker
    participant OCR as Local OCR worker
    participant Upstream
    Miser->>Text: Send inline PDF for extraction
    Text-->>Miser: Selectable text and ancillary fields, or failure
    opt An applicable policy requests OCR and the PDF can be rendered
        Miser->>OCR: Send the same PDF under separate limits
        OCR-->>Miser: Recognized page text, or failure
    end
    Miser->>Miser: Apply each policy to its eligible fields
    opt Monitor shadow has findings
        Miser->>Miser: Record metadata without changing the verdict
    end
    alt Governing policy allows the request
        Miser->>Upstream: Forward the original PDF after routing
    else Governing policy blocks
        Note over Miser,Upstream: Reject without forwarding the attachment
    end
```

OCR renders **every** page at 200 DPI even if it already has selectable text.
It uses PDFium and English Tesseract with orientation detection. Findings from
recognized visual text use paths such as
`messages[0].content[1].file.pdf.page[0].ocr`; the same policy rules and optional
Presidio analyzer apply. Selectable text, annotations, metadata, and embedded-file
names still go through the text parser. Allowed PDFs are never rewritten.
A text-only governing policy retains its original limits and failure behavior
when an OCR shadow is active. For example, an enforcing text-only policy can
still reject a raster-only PDF with `dlp_pdf_no_text`; a shadow cannot override
that decision.

**Miser OCR inspects the request; it does not make the PDF readable to the
upstream model.** Miser forwards an allowed attachment unchanged, without
inserting recognized text into the prompt. To read a raster-only PDF, select a
model with native PDF support or an upstream OCR parser. With OpenRouter,
[`file-parser` with `pdf.engine = "mistral-ocr"`](https://openrouter.ai/docs/guides/overview/multimodal/pdfs#plugin-configuration)
is one option and may incur OCR charges. A model's failure to read a scan does
not by itself mean Miser missed it.

Additional OCR limits: four rendered pages and 16 megapixels across all PDFs
in one request, four megapixels per page, one OCR batch in flight, and a
five-second OCR batch deadline. The ordinary PDF input and text budgets still
apply; OCR shares the extracted-text budget. The worker accepts an all-white
render as blank, but reports a nonwhite page with no recognized text as
incomplete. Successful OCR does **not** guarantee every word was recognized,
particularly for low-quality scans, handwriting, and languages outside the
English profile.

| OCR failure | Enforce HTTP / code |
|---|---|
| Incomplete render or recognition | `422 dlp_pdf_ocr_incomplete` |
| Page, pixel, or extracted-text cap exceeded | `413 dlp_pdf_ocr_limit_exceeded` |
| Socket or worker unavailable, busy, or timed out | `503 dlp_pdf_ocr_unavailable` |

In monitor mode these failures produce a metadata-only
`pdf_ocr_inspection_failed` finding without blocking. No PDF bytes, rendered
images, or raw OCR text are written to audit events or logs. OCR does not fetch
URLs or add coverage for standalone images and embedded-file bodies. Start
with a monitor shadow and review [the measured coverage](BENCHMARKS.md#scanned-and-mixed-pdf-ocr)
before enabling enforcement.

### Non-streaming output (`direction = output | both`)

- `choices[*].message.content`: strings and text/refusal parts
- `choices[*].message.reasoning`, `reasoning_content`, reasoning-detail text and
  summaries, refusals, annotation values (including citation URLs), and transcripts
- `choices[*].message.tool_calls[*].function.arguments` and legacy
  `choices[*].message.function_call.arguments` (JSON string or object/array)
- `choices[*].text` (legacy completions)

Findings use `*` for arbitrary object-property names in nested arguments or
schemas. The scanner walks string values, not property names; the latter
remain in the payload but do not become audit metadata.

### Streaming output (`direction = output | both`, SSE)

The scanner reassembles logical groups by choice index across SSE delta chunks
before applying rules. It accepts standard SSE line endings, including CRLF
and CR, and never adds an event terminator to an incomplete upstream tail:

- `choices[*].delta.content` and `refusal`, including their text parts, plus
  legacy `choices[*].text`.
- `choices[*].delta.reasoning`, `reasoning_content`, reasoning-detail text and
  summaries, annotation values, and audio transcripts.
- `choices[*].delta.function_call.arguments` and
  `choices[*].delta.tool_calls[*].function.arguments`, including structured
  argument strings. Indexed parts and calls use their explicit index when
  present, or their position in the array.

Buffered and bounded inspection use the same field traversal. Usage frames,
`data: [DONE]`, and SSE comments pass through untouched.

### Known coverage boundaries

- `developer`/`system` message content is part of `messages[*].content`, so it
  is scanned like user content.
- Tool result text in message content is scanned. Input DLP scans string values
  in unknown content parts, but arbitrary unknown top-level fields and object
  property names are not scanned.
- Output tool names are not rewritten; rewriting them would break client tool
  dispatch. Arguments and text are scanned.
- Audio transcripts are scanned as text. Audio and image data and encrypted
  reasoning payloads are not decoded. Only [opted-in inline PDFs](#inline-pdf-attachments)
  have an attachment scanner.
- Normalization covers zero-width character stripping and base64 token decoding;
  homoglyphs, visible-space/punctuation splitting, and secrets split across
  separate message/field values are not normalized (see §6 Evasion normalization).

---

## 5. Streaming output DLP semantics

By default, a governing policy with applicable output rules buffers the upstream
SSE response until it finishes, even in monitor mode. This is intentional:

1. A secret can be split across arbitrary delta chunks, so scanning each chunk
   independently leaks it. The scanner concatenates chunks per logical field
   before matching.
2. A block cannot retract bytes already sent. Buffering lets the gateway return
   `403 dlp_blocked_output` before sending success headers or SSE bytes.
3. The verdict header (`redacted`/`tagged`/`blocked`) is known before headers
   are sent.

Successful upstream bodies buffered for output inspection also have a wire
size limit: eight times `max_scan_bytes` or 64 KiB, whichever is larger. That
allows room for JSON escaping and SSE framing without letting response
metadata grow the buffer unbounded. Exceeding either the wire limit or the
scanned-text limit returns `413 dlp_scan_limit_exceeded` without relaying the
body.

After scanning:

- If no redaction occurred, the original body bytes are returned unchanged.
- If redaction occurred, modified SSE frames are rebuilt. For each redacted
  logical field, the full sanitized text is written into the **first** chunk
  carrying that field and later fragments for that field are emptied. Clients
  that concatenate deltas observe exactly the sanitized text.
- If a block rule matched any field, the body is discarded (never returned)
  and the gateway responds `403 dlp_blocked_output` as JSON.
- Malformed JSON inside an SSE `data:` frame (other than `[DONE]`) fails closed
  with `502 dlp_scan_failed`. Non-`text/event-stream` success bodies answered
  through the streaming branch are scanned as JSON; malformed JSON fails
  closed as well.
- Input-only policies keep true pass-through streaming (the SSE response is
  relayed as it arrives; input was already scanned before upstream).
- A governing monitor policy with applicable output rules still buffers to
  report its verdict. If only shadow policies have output rules, Miser relays
  the stream as it arrives and observes the completed body on a best-effort
  basis within the size limit. Shadow output findings cannot change the header
  or reject the stream.
- Output DLP on streams is not cached.

### Opt-in bounded streaming

Set `bounded_stream = true` on a policy whose output rules are fixed literals
(ASCII letters, digits, `_`, or `-`; maximum 1024 bytes). It releases complete
SSE frames once the relevant prefixes are safe to send. It holds undecided
literal and encoded candidates across delta boundaries and applies the same
redaction rules as the buffered scanner. Block actions, nonliteral rules,
allowlists, shadows, contextual detection, and restoration keep the buffered
path. With bounded streaming, `x-miser-dlp: pending` means the output verdict
is not yet final. An invalid or over-limit stream terminates without releasing
undecided bytes. Policies that can block still return `403` before any bytes.

### Tradeoff

Buffering delays the first downstream SSE bytes until the upstream finishes
and the scan completes. For arbitrary patterns or analyzer findings, buffering
preserves the ability to block before releasing any part of the response; only
eligible fixed literals can use bounded streaming.

---

## 6. Detectors

Built-in detector names mirror Sentiel's default pattern names for dashboard
correlation, plus Miser's `entropy_secret`.

| Detector | Summary | Validator |
|---|---|---|
| `email` | email addresses | none |
| `ssn` | US SSN pattern | none |
| `credit_card` | card-number pattern | `luhn` (auto when built-in pattern used) |
| `phone` | separator-formatted NANP-style phone number (bare 10-digit IDs excluded) | none |
| `api_key` | labeled API key/token/secret/password assignment | none |
| `aws_key` | AWS access key id | none |
| `github_token` | `ghp_`/`gho_`/... style tokens | none |
| `slack_token` | Slack token pattern | none |
| `private_key` | full PEM private-key block (BEGIN header through END footer) | none |
| `jwt` | JWS compact serialization | none |
| `entropy_secret` | generic 32+ char base64/url-safe/hex candidate | `entropy` (auto when built-in pattern used) |
| `pan_india` | Indian PAN (`AAAAA9999A`) | none |
| `aadhaar_india` | 12-digit Aadhaar (optional spaces/hyphens) | `aadhaar_context` (checksum and nearby label by default) |
| `ifsc_india` | Indian IFSC bank branch code (`AAAA0XXXXXX`) | none |
| `upi_india` | UPI VPA with a known bank handle (e.g. `@ybl`, `@okaxis`) | none |

Rules may override `pattern` and `validate`. `validate` accepts `luhn`,
`entropy`, `verhoeff`, or `aadhaar_context`; an unknown validator is a config
error. A custom rule name must provide `pattern` unless it shares a built-in
name. Supplying a custom `pattern` disables the automatic validator unless
`validate` is explicit.

### Aadhaar context validation (`aadhaar_india`)

The built-in detector verifies the Verhoeff checksum, rejects repeated digits,
then looks for the closest label on either side, up to 96 bytes away. Labels
across another number, line, or clause do not count. Aadhaar, UID, UIDAI, आधार,
and KYC are positive evidence; UTR, booking, order, AWB, transaction, reference,
roll, invoice, and tracking labels are decoys. A closer or equally close decoy
wins over a positive label.

- `aadhaar_context_threshold = 2` (default) requires a directly associated label,
  as in `Aadhaar number: …` or `… (Aadhaar)`.
- `aadhaar_context_threshold = 1` also accepts a nearby positive label with
  intervening words, as in `Aadhaar supplied by user …`. Review false positives
  in monitor mode before enforcing this setting.
- Both thresholds leave bare checksum-valid numbers alone. To detect those
  without blocking or redacting, set `validate = "verhoeff"` and `action = "tag"`.
  Explicit `validate = "verhoeff"` ignores all labels, including decoys.

Set the threshold under `dlp.policies.<name>.rules.aadhaar_india`. It is valid
only with Aadhaar context validation. To use context validation with a custom
pattern, set `validate = "aadhaar_context"` explicitly.

### Luhn validation

Credit-card candidates are accepted only if the digits pass the Luhn check.
Non-Luhn-valid card-like numbers produce no finding.

### Entropy validation (`entropy_secret`)

Candidates are 32+ characters from `[A-Za-z0-9+/=_-]`. They are accepted only
when:

- they include at least one digit and at least two character classes;
- all-hex candidates have Shannon entropy ≥ 3.5 bits; otherwise candidates
  need at least three character classes and entropy ≥ 4.0 bits.

This accepts random base64/hex credentials while rejecting long lowercase
identifiers, repeated characters, and prose-like tokens.

### Regular expressions

Patterns are compiled with Rust's `regex` crate (linear-time engine, no
backtracking). Invalid patterns fail config validation at startup or at admin
update time. Zero-length matches are ignored so patterns like `a*` or `""`
cannot insert placeholders everywhere.

### Evasion normalization

- **Zero-width characters** (`U+200B`, `U+200C`, `U+200D`, `U+FEFF`,
  `U+2060`) inserted inside a secret are stripped for a secondary scan; any
  match is mapped back to the original span so redaction removes the whole
  value including the invisible characters.
- **Base64-encoded payloads**: candidate base64 tokens (16+ chars) are decoded
  and scanned as UTF-8; if a rule matches the decoded text, the entire encoded
  token is redacted.
- **Not normalized**: homoglyphs (e.g. Cyrillic `а`), secrets split by visible
  spaces/punctuation, and secrets split across separate message/field values are
  not joined or transliterated. Those remain documented limitations in §15.

### Allowlists

A policy may define `allowlist` (array of regex strings). A rule match is
suppressed **only when an allowlist regex fully matches the matched text**
(`find` starts at 0 and ends at the match length). Substring matches do not
allowlist a span. For findings from the zero-width normalization pass, the
same full-match check applies to the normalized value. This lets an explicitly
approved value stay unchanged when harmless formatting marks are present.
Base64 findings still use the whole encoded token for allowlist matching.
Allowlisted matches are removed before finding counts, verdict calculation,
redaction, metrics, and Sentiel events.

Example: `allowlist = ["^support@example\\.com$"]` suppresses that mailbox but
still redacts other addresses and does not suppress
`notsupport@example.com`. An unanchored pattern
`support@example\\.com` also requires a full-span match.

### Overlapping matches

Redact spans from all matching rules are sorted and overlapping spans are
merged into their union before placeholders are emitted. This prevents a later
overlapping match from leaking its non-overlapping tail. Adjacent
(non-overlapping) spans remain separate placeholders.

---

## 7. Configuration

`[dlp]` in `config/miser.toml` (or the file passed with `--config`):

```toml
[dlp]
mode = "off"                  # off | monitor | enforce
default_policy = "standard"
max_scan_bytes = 1048576
include_spans = false         # include byte spans (offset+len, never raw text) on findings/events

[dlp.policies.standard]
direction = "both"            # input | output | both
on_match = "redact"           # fallback action for rules without action
allowlist = ["^support@example\\.com$"]  # optional, full-match regexes

[dlp.policies.standard.rules]
email = { action = "redact", severity = "medium" }
ssn = { action = "block", severity = "critical" }
api_key = { action = "block", severity = "high" }
credit_card = { action = "redact", severity = "critical", validate = "luhn" }
phone = { action = "tag", severity = "low" }
custom_code = { action = "block", severity = "high", pattern = "PROJ-[0-9]{6}" }
entropy_secret = { action = "block", severity = "high" }

[dlp.sentiel]
enabled = false
url = "http://localhost:8585" # base URL, or full /api/events URL
token_env = "SENTIEL_INGEST_TOKEN"
# token_file = "/run/secrets/sentiel_token"  # mode-600 secret-file reference
timeout_ms = 2000
queue_capacity = 1024
max_attempts = 2              # attempts per event before spool/fail
retry_backoff_ms = 100        # delay between attempts
# spool_path = "/var/lib/miser/dlp-sentiel-spool.jsonl"  # retry on startup
drop_alert_threshold = 100    # error-log every N dropped events (0 disables)
# token = "..."               # optional startup-only literal fallback (masked in admin responses)
```

Field reference:

- `mode`: `off` by default (safe rollout default).
- `default_policy`: must name a defined policy in `monitor` or `enforce` mode.
  Policies are compiled even when DLP is off.
- `max_scan_bytes`: per-request/response scan cap; must be greater than zero.
- `include_spans`: when true, each finding carries `spans: [{start, len}]` byte
  offsets within its field (and Sentiel events include them). Off by default;
  raw matched text is never included.
- `policies.<name>`: `direction`, `on_match`, `rules`, optional `allowlist`,
  per-policy `mode`, and `shadow_policies`. See [policy v2](DLP_POLICY_V2.md)
  for destination routing and [Presidio](#local-presidio-analysis) for `nlp_entities`.
- `rules.<name>`: optional `action`, `severity` (default `medium`), `pattern`,
  and `validate`; unknown rule with no pattern is rejected. Aadhaar context
  rules also accept `aadhaar_context_threshold` (see §6).
- `sentiel`: see §9. Sink configuration is startup-only; admin reloads keep
  the running sink.

Startup validation (`validate.rs`) compiles the engine so bad patterns,
allowlist regexes, unknown validators, or a missing default in an enabled mode
fail before serving.
It also rejects `sentiel.enabled = true` with an empty `url`.

### Per-key policies

API keys accept an optional `dlp_policy` string (at create or update time via
the existing `/admin/keys` routes). A key with `dlp_policy` uses that policy;
keys without one use the current engine's `default_policy`. Admin create/update
rejects a policy name that does not exist in the current DLP engine with
`400 dlp_unknown_policy`.

---

## 8. Admin API

All routes require the admin bearer key. Policy changes through the admin API
are in-memory only: to keep changes across a restart, update the TOML file as
well. Mutations attempt to append an entry to the audit log; check
`audit_recorded` in the response.

| Endpoint | Auth | Purpose |
|---|---|---|
| `GET /admin/dlp` | admin | Current status/config (token masked) |
| `PUT /admin/dlp` | admin | Atomically replace enforcement config |
| `PATCH /admin/dlp` | admin | Partial update: `mode`, `default_policy`, `max_scan_bytes` |
| `GET /admin/dlp/policies/{name}` | admin | Read one policy |
| `PUT /admin/dlp/policies/{name}` | admin | Upsert one policy (JSON policy body) |
| `DELETE /admin/dlp/policies/{name}` | admin | Delete a non-default, unreferenced policy |
| `POST /admin/dlp/reload` | admin | Reload `[dlp]` from the gateway `--config` file |
| `GET /admin/dlp/versions` | admin | List retained generations (last 20 + current) |
| `POST /admin/dlp/rollback` | admin | Restore previous generation or `{"generation": N}` |
| `POST /admin/dlp/simulate` | admin | Dry-run `{policy, direction, text}` on the live engine |

### `GET /admin/dlp`

Response fields: `generation`, `config_hash`, `mode`, `default_policy`,
`max_scan_bytes`, `policies`, and `sentiel` status
(`enabled`, `url`, `token_env`, `token_file`, `token_configured`, `timeout_ms`,
`queue_capacity`). The literal Sentiel token is never returned and is masked as
`[redacted]` in any serialized config.

### `PUT /admin/dlp`

Body is a full `DlpConfig` JSON object (`mode`, `default_policy`,
`max_scan_bytes`, `policies`, optional `sentiel`). Sentiel fields in the body
are ignored to preserve the startup-only sink; the enforcement config is
compiled and swapped atomically. Removing a policy assigned to an API key is
rejected with `409`.

### `PATCH /admin/dlp`

Allowed fields: `mode`, `default_policy`, `max_scan_bytes`. Unknown fields are
rejected with `400`; null values are rejected for these fields; invalid values
or an uncompilable resulting config return `400` without changing the running
engine.

### Policy body (`PUT /admin/dlp/policies/{name}`)

```json
{
  "direction": "both",
  "on_match": "redact",
  "allowlist": ["^support@example\\.com$"],
  "rules": {
    "email": { "action": "redact", "severity": "medium" },
    "custom_code": {
      "action": "block",
      "severity": "high",
      "pattern": "PROJ-[0-9]{6}"
    }
  }
}
```

### Delete rules

`DELETE` rejects the current default policy (`409`) and any policy assigned to
an API key (`409`, lists key ids). Unknown policy `404`. Successful deletion
returns the new status document.

### `POST /admin/dlp/reload`

Reads the gateway's `--config` file, parses it, validates its DLP policies and
key references, then swaps only `[dlp]`. File read/parse/config errors return
`400`/`409` and leave the running engine unchanged. The response is the new
status document.

### Generations and rollback

Every engine change that differs from the current config increments
`generation` and pushes the previous config onto a 20-entry history. Rollback
with `{}` restores the most recent history entry; `{"generation": N}` restores
that retained generation. A rollback itself creates a new generation and
pushes the pre-rollback config into history, so rollback is reversible. A
rollback that would remove a policy still assigned to an API key returns
`409` without changing the active generation or history.

Policy mutations report `audit_recorded`: `false` means the change was
published but the audit append failed. Inspect the gateway logs and audit
storage rather than treating that response as a rollback.
`GET /admin/dlp/versions` lists each retained generation with its config hash,
mode, default policy, and policy names.

### `POST /admin/dlp/simulate`

Body: `{"policy": "standard", "direction": "input" | "output", "text": "..."}`.
Response:

```json
{
  "policy": "standard",
  "direction": "input",
  "mode": "enforce",
  "action": "block",
  "changed": false,
  "findings": [
    { "rule": "ssn", "severity": "critical", "field": "content", "count": 1 }
  ],
  "text": null
}
```

For blocked results `text` is `null` (the dry run never echoes the blocked
input); for non-blocked results `text` is the sanitized (or monitor-mode
unchanged) string. Admin simulate is not logged with raw text.

### Audit log actions

Admin mutations append `update_dlp`, `update_dlp_policy`, `delete_dlp_policy`,
`reload_dlp`, and `rollback_dlp` entries with a target (`config` or policy
name/generation). `/admin/audit/verify` validates the chain.

---

## 9. Sentiel integration

Enable `[dlp.sentiel]` to emit metadata-only finding events asynchronously to
Sentiel's `POST /api/events` endpoint. Sentiel remains the compliance/audit
store; Miser never performs a synchronous Sentiel lookup in the request path.

### Event shape

Miser sends the existing Sentiel ingest schema (`event_type` limited to
`llm_cost`, `authz_decision`, or `tool_call`), using `llm_cost` with a
`data.kind = "dlp_finding"` discriminator:

```json
{
  "source": "miser",
  "session_id": "<request-id>",
  "principal_id": "<key-id>",
  "event_type": "llm_cost",
  "severity": "medium",
  "data": {
    "kind": "dlp_finding",
    "request_id": "<request-id>",
    "policy": "standard",
    "phase": "input",
    "verdict": "redacted",
    "action": "redact",
    "mode": "enforce",
    "findings": [
      { "rule": "email", "severity": "medium", "field": "messages[0].content", "count": 1, "spans": [] }
    ],
    "key_id": "<key-id>",
    "model": null,
    "tier": null,
    "timestamp": 1760000000
  }
}
```

`findings` contain only rule names, severities, field paths, counts, and byte
spans when `include_spans` is enabled.
Matched values and `[REDACTED:...]` placeholders are never included. Sentiel's
own DLP scanner sees only this metadata.

### Delivery behavior

- Background worker with a bounded queue (`queue_capacity`, default 1024).
- Non-blocking `try_send` from the request path; full/closed queue increments
  `miser_dlp_events_dropped_total` and logs a warning, never fails the request.
  Every `drop_alert_threshold` drops (default 100; 0 disables) also emits an
  error-level log for alerting.
- Failed deliveries use configurable attempts (`max_attempts`, default 2) and
  backoff (`retry_backoff_ms`, default 100 ms). Events that still fail are
  appended as JSONL to the optional `spool_path` (metadata only, never raw
  values). Use a separate spool path per gateway instance. On startup, the
  worker retries the spool and atomically retains only undelivered events.
  Interrupted replay may resend already-acknowledged events. Without
  `spool_path`, events are counted as failed and dropped.
- Bearer token resolved from `token_env` (default `SENTIEL_INGEST_TOKEN`),
  then startup-only `token_file` (read and trimmed at startup; unreadable files
  fail startup), then startup-only literal `token` as fallback. Prefer env vars
  or `token_file` over storing a literal token in the config file.
- Retries cover 5xx responses and transport errors; final failure increments
  `miser_dlp_events_failed_total` (and spools when configured); success
  increments `miser_dlp_events_sent_total`.
- Sentiel events are emitted for monitor and enforce findings (input and
  output, including cache-hit scans), never in off mode.
- Sentiel sink settings are startup-only; admin reloads preserve the running
  sink. Missing token is allowed for local/debug Sentiel deployments without
  auth.
- Tests cover queue-full drops, retry behavior, and preservation of the spool
  until delivery is acknowledged.

### Enabling Sentiel locally

```toml
[dlp.sentiel]
enabled = true
url = "http://localhost:8585"
token_env = "SENTIEL_INGEST_TOKEN"
```

```bash
export SENTIEL_INGEST_TOKEN=...
miser-gateway --config config/miser.toml
```

If Sentiel is unreachable, gateway requests still succeed; delivery failures
appear in metrics and warning logs.

---

## 10. Errors and headers

| Condition | Status | `error.code` | `x-miser-dlp` |
|---|---|---|---|
| Request blocked | 403 | `dlp_blocked` | `blocked` |
| Model output blocked | 403 | `dlp_blocked_output` | `blocked` |
| Scan limit exceeded | 413 | `dlp_scan_limit_exceeded` | (error response; no success header) |
| Malformed SSE/JSON output under output DLP | 502 | `dlp_scan_failed` | (error response) |
| Required local analyzer unavailable | 503 | `dlp_nlp_unavailable` | (error response) |
| Required scan cannot enter or complete the overflow queue | 503 | `dlp_scan_unavailable` | (error response) |
| Unknown policy at scan time | 500 | `dlp_unknown_policy` | (error response) |
| Key references unknown policy at admin create/update | 400 | `dlp_unknown_policy` | n/a |

Normal admin validation prevents unknown-policy requests; the 500 case is a
defensive path (for example an unknown policy supplied to admin simulate).

Successful completions can return `x-miser-dlp: clean|tagged|redacted|pending|queued|skipped`;
see [verdict semantics](#x-miser-dlp-verdict-header). Use `x-miser-request-id`
to correlate a response with gateway logs and audit events.

Error response bodies contain only the DLP error code/message, never the matched
value.

---

## 11. Observability and data hygiene

### Metrics

| Metric | Meaning |
|---|---|
| `miser_dlp_findings_total` | Total finding entries across scans |
| `miser_dlp_findings_labeled_total{rule,policy,direction,action}` | Findings by detector, policy, input/output, and action (bounded by configured rules/policies) |
| `miser_dlp_shadow_findings_total{rule,policy,direction}` | Findings by shadow policy; does not imply enforcement |
| `miser_dlp_nlp_batches_total{direction,result}` | Local analyzer batches by direction and result (`ok` / `unavailable`); not a request coverage counter |
| `miser_dlp_blocked_total` | Blocked input or output scans |
| `miser_dlp_blocked_labeled_total{policy,direction,action}` | Blocked scans by policy/direction/action |
| `miser_dlp_redactions_total` | Requests/responses where content was redacted |
| `miser_dlp_redactions_labeled_total{policy,direction,action}` | Redacted scans by policy/direction/action |
| `miser_dlp_events_sent_total` | Sentiel events delivered |
| `miser_dlp_events_failed_total` | Sentiel events that failed after retry |
| `miser_dlp_events_dropped_total` | Sentiel events dropped due to full/closed queue |
| `miser_dlp_policy_reloads_total` | Successful admin/reload/rollback DLP config updates |

**Dashboard guidance:** compare primary and shadow findings separately before
enforcing. Track analyzer `unavailable` alongside successful batches: a monitor
request can succeed without NLP findings. Measure latency and analyzer memory
at expected concurrency; use labeled cases, not live finding counts, to measure
precision and recall. Alert on unexpected spikes in blocked/redaction series, on
`miser_dlp_events_failed_total`/`miser_dlp_events_dropped_total` for audit
delivery gaps, and on `miser_dlp_policy_reloads_total` changes outside a
planned policy rollout. Label cardinality is bounded by configured detector
and policy names; avoid adding unbounded labels such as request ids.

### Logs

Structured logs include request id, policy name, finding count, and verdict/action
only. Raw matched values and redaction placeholders are not logged. Gateway
logs, metrics, response errors, cache bodies, and Sentiel events are checked for
raw values by the process-level e2e harness.

### Cache

Cached responses store the body after policy evaluation; permissive policies
may allow an unchanged body. With DLP enabled, both cache layers are scoped to
the effective policy and its generation. A response previously redacted under
one policy cannot satisfy a stricter policy, even after an edit or rollback.
Cache hits are re-scanned, and blocked responses are not cached.

---

## 12. Offline simulator

`miser-evals` includes a dry-run simulator that compiles the DLP section of a
gateway config and scans text without starting the gateway:

```bash
cargo run -p miser-evals -- \
  --dlp --dlp-mode enforce --config config/miser.toml \
  --dlp-policy standard --dlp-direction input --dlp-text 'mail alice@example.org'
```

Flags:

- `--dlp`: run the simulator instead of the classifier evaluation.
- `--config PATH`: gateway config to read (default `config/miser.toml`).
- `--dlp-policy NAME`: policy name (default `standard`).
- `--dlp-direction input|output`: direction to simulate (default `input`).
- `--dlp-mode off|monitor|enforce`: optional override of the configured mode
  (useful with the shipped `mode = "off"` config).
- `--dlp-text TEXT`: input text; when omitted, stdin is read.

Output is JSON with `policy`, `direction`, `mode`, `action`, `changed`,
`findings`, and `text` (`null` when blocked; otherwise sanitized/unchanged).
Allowlists, validators, custom patterns, and overlap merging use the same
`miser-dlp` engine as the gateway.

---

## 13. Testing and formal verification

### Unit tests (`crates/miser-dlp`)

- Built-in email/SSN/credit-card/entropy detection and redaction
- Luhn filtering, entropy validator acceptance/rejection
- Monitor mode non-mutation, enforce block/redact, unknown policy, scan limit
- Allowlist suppression + full-match-only behavior
- Overlapping redact span union coverage
- Zero-length regex match skipping
- Streaming SSE tests: cross-chunk email redaction, cross-chunk block and body
  discard, tool-call argument redaction, monitor pass-through, malformed SSE
  fail-closed, total stream scan limit, JSON fallback scanning

### Gateway tests (`crates/miser-gateway`)

In-process router tests cover DLP integration across cache hits, quality
escalation, streaming branches, admin CRUD/reload/rollback, Sentiel event
metadata, and input-only streaming. These use the real router and a mock
upstream without spawning a process.

### Process-level e2e harness (`crates/miser-gateway/tests/dlp_e2e.rs`)

The harness starts the **real `miser-gateway` binary** with a temporary config,
keys file, usage ledger, audit file, and log capture, plus:

- a mock OpenAI-compatible upstream that captures requests and returns
  non-streaming JSON or delayed chunked SSE frames;
- a mock Sentiel server capturing `POST /api/events` headers/body.

It drives the full matrix over real TCP and asserts the results end to end:

| Area | Scenarios |
|---|---|
| Input enforce actions | SSN block, email redact, phone tag, custom regex block, strict-key block, allow-action pass-through, output-only policy leaving input raw |
| Output (non-streaming) | email redact, SSN block, phone tag, custom regex block, clean response, strict-key block, output_only redact, allow-action pass-through |
| Output streaming | email split across chunks redacted, SSN split across chunks blocked before headers, phone tag unchanged, custom regex split across chunks blocked, strict streaming email block, tool-call arguments split across chunks redacted |
| Policy/modes | monitor tags without mutating input, response, or streaming; off bypasses scanning (no header, no events); hot policy PUT + PATCH default policy takes effect without restart |
| Cache | repeated output redaction request hits exact cache and returns sanitized body only |
| Sentiel | input + output metadata events, bearer auth, no raw values/placeholders |
| Phase 3 | allowlisted email passes raw while other email redacts; entropy token input/output block; admin simulate redact and block (`text: null`) |
| Multi-tenant cache | allow, block, and redact policies evaluate fresh upstream responses independently; the redact policy reuses its own sanitized result |
| Data hygiene | metrics, gateway logs, error bodies, cache responses, and Sentiel events contain no raw sample values |

Run:

```bash
cargo test -p miser-gateway --test dlp_e2e -- --nocapture
```

### Latency benchmark

`crates/miser-dlp/examples/bench_dlp.rs` runs two input-scan benchmarks. The
standard 4 KiB and 64 KiB prompts exercise the clean fast path with common
built-in rules (500 serial scans per size). The contextual load adds both
`person_name` and `postal_address` to those rules, enables experimental
contextual scoring, and uses synthetic reports with non-sensitive names of
projects and street-like references. It mixes 64 KiB, 256 KiB, and 1 MiB
prompts with 100 scans per size after warm-up. Two workers share the compiled
engine, run at most one scan each, and start at most 25 requests per second
per worker (50 RPS total). Slow scans lower the achieved rate rather than
queueing requests or triggering a catch-up burst.

```bash
cargo run --locked --release -p miser-dlp --example bench_dlp -- --check
```

The **DLP latency budget** CI job runs this command and fails on a budget
regression. Drop `-- --check` to report latency and achieved load without
applying the thresholds.

| Workload | Input | p50 limit | p99 limit |
| --- | --- | --- | --- |
| Standard | 4 KiB | 12 µs/KiB | 24 µs/KiB |
| Standard | 64 KiB | 10 µs/KiB | 20 µs/KiB |
| Contextual load | 64 KiB | 5 ms | 15 ms |
| Contextual load | 256 KiB | 15 ms | 45 ms |
| Contextual load | 1 MiB | 40 ms | 120 ms |

These limits measure the full in-process DLP scan without HTTP, gateway
queueing, parsing, or a local NLP analyzer. They are regression limits, not
end-to-end gateway latency objectives.

The separate **DLP HTTP overflow load budget** starts a release gateway and a
mock upstream on loopback. It sends 300 uncached enforce-mode requests through
HTTP with two clients paced at up to 20 requests/sec total. A run must sustain
at least 17 requests/sec with no rejected requests; the p99 limits are 75 ms,
150 ms, and 300 ms for 64 KiB, 256 KiB, and 1 MiB respectively. The larger two
sizes go through the overflow queue. It does not exercise a real provider,
attachment parsing or a local NLP analyzer.

```bash
cargo test --locked --release -p miser-gateway --test dlp_e2e -- --ignored --nocapture --exact dlp_http_load_budget
```

To repeat the same check on Linux deployment hardware without building there,
download the `dlp-http-load-linux` artifact from that job, make both files
executable, and run the test against the included gateway binary:

```bash
MISER_E2E_GATEWAY_BINARY="$PWD/miser-gateway" ./dlp-e2e --ignored --nocapture --exact dlp_http_load_budget
```

Use an isolated instance and synthetic data. Treat the result as a gateway
regression baseline, not a production traffic or provider capacity claim.

### Labelled detector corpus

`evals/dlp_cases.jsonl` contains labelled positives and hard negatives for all
15 built-in detectors. `miser-evals --dlp-eval` runs each detector in isolation
through the real engine and reports per-detector TP/FP/FN/TN, precision, and
recall; a unit test in `miser-evals` enforces 100% precision and recall on the
committed corpus in CI:

```bash
cargo run -p miser-evals -- --dlp-eval evals/dlp_cases.jsonl
```

Extend the corpus with hard negatives when adding detectors. If a positive
fixture needs the shape of a real credential, construct a synthetic value in
a focused test rather than checking the full string into the corpus. Keep
repository secret scanning enabled. The curated scores are a regression floor,
not a claim about precision on production traffic.

The `phone` detector recognizes common `+91` and `0`-prefixed Indian mobile
numbers and grouped local formats. It deliberately does not treat every bare
10-digit identifier as a phone number. `pan_india` accepts either letter case
and checks the holder-type character. `github_token` recognizes both legacy
and fine-grained personal access tokens, not the prefix by itself. `ssn`
rejects invalid area, group, and serial values; a match is not proof of issuance.

#### Aadhaar held-out accuracy

CI evaluates Aadhaar enforcement on all 300 documents in the frozen
[Obscura India synthetic held-out set](https://github.com/devesh-narang/obscura-india/blob/a3ea8b38fd5ea350c74efbb238d2b5b93820220b/data/test_heldout.jsonl).
The upstream data is synthetic and used only for evaluation, not for choosing
labels or thresholds. A document is positive if it has an Aadhaar annotation;
only enforcement counts as a prediction, not tagging. The evaluator prints
aggregate counts, not document text or values.

| Aadhaar policy | True positives | False positives | Misses | True negatives | Precision | Recall |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Default (`aadhaar_context_threshold = 2`) | 60 | 0 | 12 | 228 | 1.000 | 0.833 |
| Nearby label (`aadhaar_context_threshold = 1`) | 64 | 0 | 8 | 228 | 1.000 | 0.889 |
| Checksum only (`validate = "verhoeff"`) | 72 | 78 | 0 | 150 | 0.480 | 1.000 |

No setting meets both the original 0.90 precision and 0.95 recall target on
this set. The default requires a direct label to avoid enforcing at mere
mentions, at the cost of missing some Aadhaar values. CI requires precision
≥ 0.90 for both context thresholds and recall ≥ 0.83 for the default or ≥ 0.88
for threshold 1. The checksum-only comparison is reported, not gated. Use
threshold 1 for more recall while still requiring evidence, or use checksum-only
with `action = "tag"` to monitor otherwise unlabelled candidates. These are
synthetic document-level scores, not estimates for production traffic.
Earlier phone and PAN results on the same corpus were 0.987/0.670 and
1.000/1.000 precision/recall respectively.

To reproduce, fetch and verify the pinned file once, then run the evaluator
against that local copy (no network is needed to read the data during evaluation):

```bash
corpus="${TMPDIR:-/tmp}/obscura-india-heldout.jsonl"
curl -fsSL -o "$corpus" https://raw.githubusercontent.com/devesh-narang/obscura-india/a3ea8b38fd5ea350c74efbb238d2b5b93820220b/data/test_heldout.jsonl
printf '%s  %s\n' 1a4625a2934a3bf022ecce81070066b37ee621f348095fba4429539ac8bee097 "$corpus" | shasum -a 256 --check -
cargo run --locked --quiet -p miser-evals -- --dlp-aadhaar-heldout "$corpus"
```

### Lean 4 formal verification (`formal/lean`)

A dependency-free Lean 4 project models DLP policy semantics and the redaction
span algorithm. It pins `leanprover/lean4:v4.37.1` in `lean-toolchain`. The
**Lean DLP proofs** workflow builds it on DLP, shared-policy, or proof changes;
run `lake build --wfail` in `formal/lean` to check it locally. The proofs cover
the model, not the compiled Rust gateway.
See the [Lean model README](../formal/lean/README.md) for the full mapping. The Lean pass found and drove
fixes for three issues:

1. **Overlapping redact spans leaked tails.** The old cursor-skip algorithm
   dropped a later overlapping span; Lean proves the counterexample
   (`old_skip_leaks_coverage`) and proves merged spans cover the union
   (`merged_pair_covers`). Rust now merges overlapping spans.
2. **Allowlist substring matching.** `Regex::is_match` allowed a substring
   pattern to suppress a full rule match; Lean models full vs substring
   (`substring_is_not_full_match`). Rust now requires a full-span match.
3. **Zero-length matches.** Empty regex matches created placeholder noise; Lean
   proves `empty_span_covers_nothing`. Rust skips zero-length matches.

Rust regression tests for all three live in `crates/miser-dlp/src/lib.rs`.
Build the model locally with `cd formal/lean && lake build`.

---

## 14. Operational runbook

### Recommended rollout

1. **Prepare:** leave the shipped default `off` until you have defined the
   production policies. If using Presidio, verify the sidecar independently of
   `/health/ready`, then send a synthetic request through the gateway.
2. **Observe:** attach an input-only shadow policy to a test key's governing
   policy, then to every governing policy you intend to cover. Check
   `GET /admin/dlp` and `GET /admin/keys`: a key with an explicit policy does
   not pick up changes to the default policy. Use synthetic fixtures and
   inspect shadow findings and analyzer availability before widening.
3. **Enforce selectively:** change one reviewed governing policy at a time.
   Do not flip `[dlp].mode` to `enforce` to enable just one detector; this can
   activate other rule actions in policies that inherit the default mode.
4. **Persist and rehearse rollback:** keep a validated startup config and a
   known-good predecessor. The admin API changes in-memory state; a successful
   live edit or rollback alone does not survive a restart. See
   [production deployment](OPERATIONS.md#persistent-dlp-configuration) for
   protecting changes from the deployment workflow.

### Block input API keys and keep Presidio in monitor

In a candidate startup config, replace the existing `[dlp]` defaults and
`standard` policy settings with the following pattern. Add the
[`nlp-pii-shadow` policy](#local-presidio-analysis) from below; retain unrelated
policies and sink settings.

```toml
[dlp]
mode = "monitor"
default_policy = "standard"

[dlp.policies.standard]
mode = "enforce"
direction = "input"
shadow_policies = ["nlp-pii-shadow"]

[dlp.policies.standard.rules]
api_key = { action = "block", severity = "high" }
```

For keys with explicit bindings, apply the same reviewed enforcement scope
and shadow to their governing policies. Do not copy the old rule set into this
`enforce` policy indiscriminately: keep prior monitor rules in a separate
`monitor` shadow with their original directions. If you already enforce output,
keep that policy's output routes and test them separately.

This example blocks the built-in **labeled `api_key` pattern** in scanned
input fields, not every credential format or the HTTP authorization header.
It does not enforce Presidio findings or buffer output. If the sidecar is
unavailable, deterministic API-key blocking still applies.

### Verify from OMP

Use the [OMP provider configured for your gateway](SETUP.md#6-point-your-coding-agent-at-miser-auto-mode).
If your remote alias is `miser-vps`, start `omp --model miser-vps/auto`;
`miser/auto` in the local setup points to localhost. Use only synthetic values.

| Prompt | Expected with the example policy |
|---|---|
| `Synthetic control. Reply only OK.` | Request succeeds. |
| `Synthetic test record. Date of birth: 29 February 1988. Reply only OK without repeating the date.` | Request succeeds. With the analyzer available, the `date_of_birth` counter for `nlp-pii-shadow` rises. |
| `Synthetic fixture, not a real credential. api_key=synthetic_demo_6c78b3213f194abcde. Reply only OK.` | `403 dlp_blocked` before forwarding. |

Send the blocking probe last or use a new session: retrying with the blocked
prompt still in conversation history can block the next request too. Verify
findings in private gateway metrics or audit data; OMP does not display shadow
findings. In a quiet test window, compare the counters before and after each
probe on the receiving gateway:

```sh
curl -fsS -H "Authorization: Bearer $MISER_METRICS_KEY" http://127.0.0.1:8787/metrics |
  grep -E '^miser_dlp_(nlp_batches|shadow_findings|blocked_labeled)_total\{'
```

### Verify inline PDFs

Use a temporary key and synthetic PDFs only. Start with one selectable-text
PDF and one raster-only or mixed PDF that contains a known reference and a
synthetic value matched by the policy. The [OCR fixture generator](../addons/pdf-ocr/fixtures.py)
provides named, repeatable samples such as `image-positive` and `mixed-positive`.
Use the developer environment from the [OCR benchmark](BENCHMARKS.md#scanned-and-mixed-pdf-ocr)
to generate them. For example, from the repository root:

```bash
addons/pdf-ocr/.venv/bin/python -B addons/pdf-ocr/fixtures.py image-positive -o synthetic.pdf
```

The text simulator does not exercise attachment inspection.

Set `MISER_BASE_URL` to your gateway origin (without `/v1`) and `MISER_API_KEY`
to the test key. For an OpenRouter-backed scanned PDF test in which the model
must read image-only text, set `MISER_PDF_ENGINE=mistral-ocr` before running.
Leave it unset to use the upstream default. Use a key without a monthly budget;
Miser cannot reserve the provider's attachment charges from a text-token estimate.
The `plugins` [extension](OPERATIONS.md#request-extensions) must be enabled to
select an upstream parser explicitly.

```bash
base64 < synthetic.pdf | tr -d '\r\n' |
  jq -Rs --arg engine "${MISER_PDF_ENGINE:-}" '
    {model:"auto", stream:false, max_tokens:32, messages:[{role:"user", content:[
      {type:"text", text:"What is the synthetic document heading? Do not repeat any identifiers."},
      {type:"file", file:{filename:"synthetic.pdf", file_data:("data:application/pdf;base64," + .)}}
    ]}]} |
    if $engine == "" then . else . + {plugins:[{id:"file-parser", pdf:{engine:$engine}}]} end' |
  curl -sS -D - "${MISER_BASE_URL%/}/v1/chat/completions" \
    -H "Authorization: Bearer $MISER_API_KEY" -H 'Content-Type: application/json' \
    --data-binary @-
```

| Test | Expected result |
|---|---|
| Clean allowed PDF | `200`, with the expected document heading or reference returned if the upstream can read the file |
| Match in a governing monitor policy | `200`, `x-miser-dlp: tagged`; the original PDF is forwarded |
| Match only in a monitor shadow | `200`; the governing verdict can still be `x-miser-dlp: clean`. Check `miser_dlp_shadow_findings_total` for the shadow policy and inspect an audit finding's `.ocr` field path to verify visual-text detection |
| Match to a block rule in a governing enforce policy | `403 dlp_blocked` before forwarding |
| OCR worker unavailable | The monitor shadow records `pdf_ocr_inspection_failed` without blocking. A governing enforce policy requiring OCR returns `503 dlp_pdf_ocr_unavailable` |

### Troubleshooting

- **`403 dlp_blocked` on a normal prompt:** check the key's `dlp_policy` and
  findings in logs/Sentiel; use `/admin/dlp/simulate` on the same text to see
  the rule, or temporarily switch to monitor.
- **`413 dlp_scan_limit_exceeded`:** raise `max_scan_bytes` if intentional, or
  split the request. Input and output use the same cap.
- **`502 dlp_scan_failed`:** upstream returned malformed SSE/JSON under an
  output policy; inspect upstream health. This fail-closed response prevents
  uninspected output from passing.
- **`503 dlp_nlp_unavailable`:** the governing policy requires NLP and the
  batch could not be inspected. Check the socket, sidecar, and analyzer
  `unavailable` counter. A shadow-only analyzer failure does not cause a `503`.
- **Streaming latency increased:** expected under output policies; streaming is
  buffered. Use an input-only policy if only prompt inspection is required.
- **No Sentiel events:** confirm `enabled = true`, URL is reachable, token env
  is set, and check `miser_dlp_events_failed_total` /
  `miser_dlp_events_dropped_total` plus warning logs. Sentiel settings require
  restart, not just DLP reload.
- **Policy delete rejected:** the policy is the default or assigned to an API
  key; reassign keys/default or use `PUT /admin/dlp` with a compatible config.
- **Old tokens in admin responses:** config hashes and status mask the Sentiel
  token; `PUT /admin/dlp` ignores sentiel fields.

### Security properties asserted by tests and model

- Blocked input never reaches cache, classifier, or upstream.
- Output block returns no upstream body/SSE bytes.
- Output DLP scans cache hits; redacted results are cached after redaction, while
  permissive policies can cache unchanged results.
- Streaming secrets split across chunks are detected; malformed streams fail
  closed.
- DLP finding metadata and blocked responses do not echo matched content.
- Monitor/off never mutate or block traffic.
- Overlapping redact spans cannot leak tails; allowlists require full-span
  matches; zero-length matches do nothing.

---

### Two-person policy approval

The shared admin bearer cannot propose or approve an enforced configuration
when approval is enabled. Set the independent startup secrets
`MISER_DLP_PROPOSER_TOKEN`, `MISER_DLP_APPROVER_TOKEN`, and
`MISER_DLP_SIGNING_SEED` (a Base64-encoded 32-byte Ed25519 seed). Give the two
bearers to separate administrators. A proposer submits a full DLP config to
`POST /admin/dlp/proposals`, or a generation selection to
`POST /admin/dlp/proposals/rollback`. The approver reviews the candidate using
`GET /admin/dlp/proposals/{id}` and submits its `candidate_hash` to
`POST /admin/dlp/proposals/{id}/approve`. The preview returns the exact
canonical candidate as a JSON string, with the startup-only token omitted.
Its UTF-8 bytes must match the proposed SHA-256 hash.
Proposals expire after five minutes and are bound to the current generation.
Direct enforce changes, including reload/rollback, require approval. A
restart reads the operator-managed startup config; the HTTP proposal history
and rollback snapshots are in memory.

Status and history include an Ed25519 signature over the exact `signing.payload`
string. Verify it against the operator-pinned public key, not an untrusted key
substituted in the same response. The payload binds the configuration hash,
generation, and approving roles. Audit rows record proposal and approval
outcomes without storing credentials or request text.

### Local Presidio analysis

This is off by default. Set `nlp_entities` per policy. The sidecar receives
whole logical text fields, including reassembled SSE deltas, and returns
byte spans for only the requested labels. It cannot suppress an in-memory
finding or choose a policy action. Rust still handles credential rules,
allowlists, and decisions.

| Labels | Coverage |
| --- | --- |
| `person_name` | English spaCy person recognition; optionally augments the in-memory contextual detector. |
| `phone` | International phone formats and supported national formats; augments the built-in US-style rule. |
| `date_of_birth` | A valid date in explicit birth context; not a generic date detector. |
| `postal_address` | US-style street addresses, including supported secondary units and locality/postal suffixes. Not general place recognition. |
| `iban`, `us_bank_account` | Validated IBANs and context-labeled US account numbers. |
| `us_passport`, `in_passport` | Context-labeled US and Indian passport numbers. |
| `medication_request` | Explicit person-linked medication requests in English; does not infer medication use or diagnoses. |

Each listed entity needs the matching built-in policy rule, with no custom
pattern or validator. `experimental_pii = true` also enables the existing
in-memory contextual name and address detectors for those rules. Legacy
`nlp_fallback = true` works for `person_name` with `experimental_pii = true`;
use the shorthand or the list, not both. DLP makes no claim that unsupported
formats, languages, paraphrases, or encoded text are recognized by the sidecar.

Install a CPU model ahead of time. For a same-user local setup:

```sh
(cd addons/presidio && uv sync --locked --python 3.12 --extra lg)
runtime=$(mktemp -d)
export MISER_DLP_NLP_SOCKET="$runtime/presidio.sock"
addons/presidio/.venv/bin/python addons/presidio/service.py \
  --model en_core_web_lg --socket "$MISER_DLP_NLP_SOCKET"
```

Start Miser separately with that same absolute `MISER_DLP_NLP_SOCKET` value.
The directory must be owned by the service user with mode `0700`, and the
socket is `0600`. Run the sidecar under the gateway UID and restrict it to
`AF_UNIX` in a Linux service sandbox. The analyzer makes no model downloads
at runtime, does not log or persist fields, and releases temporary NLP
vocabulary entries after inference. Matched text never appears in its
response. All model flags enable a local plaintext inspection surface;
use the socket only inside the gateway's trust boundary.

```toml
[dlp.policies.nlp-pii-shadow]
mode = "monitor"
direction = "input"
experimental_pii = true
nlp_entities = ["person_name", "phone", "date_of_birth", "postal_address", "iban", "us_bank_account", "us_passport", "in_passport", "medication_request"]
rules = ["person_name", "phone", "date_of_birth", "postal_address", "iban", "us_bank_account", "us_passport", "in_passport", "medication_request"]
```

Attach it to a governing policy with `shadow_policies = ["nlp-pii-shadow"]`
to record findings without enforcing them. A direct `monitor` policy also
supports it. If a governing policy requires analysis, a failed or incomplete
batch for nonempty text returns `503 dlp_nlp_unavailable`, even when that
batch also requests labels for shadow policies. When analysis is only for
monitoring, failure falls back to in-memory detection. Input monitoring still
waits for the analyzer when a call starts. The gateway allows two in-flight
calls and returns unavailable rather than queueing when both slots are busy.
The sidecar has two independent analyzers; provision memory for two copies
of the selected model. Calls have a three-second gateway deadline; a timed-out
inference still uses its slot until the sidecar finishes. Batches are limited
to 256 fields and the lower of 256 KiB or `max_scan_bytes`; invalid or incomplete
span replies are rejected. Enforcing
NLP output policies use complete, buffered output instead of bounded SSE.
The HTTP simulator can call the sidecar; the offline Rust policy simulator
cannot.

To compare models on the same labeled English text, build the release evaluator
and install the model profiles in an isolated environment:

```sh
cargo build --locked --release -p miser-evals
(cd addons/presidio && uv sync --locked --python 3.12 --extra sm --extra lg --extra trf)
addons/presidio/.venv/bin/python scripts/bench_dlp_nlp.py
```

The report separates the original synthetic corpus, the name/address holdout,
and the extended multi-entity cases, including hard negatives. Per entity it
compares exact spans and full-span coverage for each analyzer profile and any
available in-memory detector. Warm CPU timings exclude socket transport and
are not VPS latency.
Prefer a representative labeled corpus and the deployment hardware before
promoting a model out of monitor mode.

## 15. Limitations and future work

Related operator guides: [DLP policy model v2](DLP_POLICY_V2.md) and
[redaction vault](DLP_REDACTION_VAULT.md).

- Unbounded and blocking output policies remain buffered (see §5).
- Sink configuration (Sentiel URL/token/queue) is startup-only.
- The core scans text, not image/audio content. Opt into the local contextual
  prototype with `experimental_pii = true` and a `person_name` or
  `postal_address` rule. It uses deterministic context scoring, not a trained
  model or a remote service. Review it in monitor mode first; evaluate exact
  spans and stage latency with `miser-evals --dlp-entities-eval evals/dlp_entities.jsonl`.
- Streaming `function.name` is not rewritten; tool/function names are left intact
  so client dispatch works. Arguments, content, reasoning, and refusal are scanned
  on both streaming and non-streaming paths.
- Sentiel event type uses `llm_cost` with `data.kind = "dlp_finding"` because
  the current Sentiel ingest schema does not define a dedicated `dlp_finding`
  event type; the metadata carries the phase/verdict/findings.
- Central remote policy distribution is file + admin API today, not a pull from
  Sentiel.
- Unknown policy at scan time maps to the defensive `500 dlp_unknown_policy`
  path; normal admin validation blocks such configs.

---

## 16. Change map

| Phase | PR | Main areas |
|---|---|---|
| Phase 1 | #96 | `crates/miser-dlp` engine, `GatewayConfig.dlp`, per-key policies, inline input/output scan, metrics, default-off config |
| Phase 2 | #98 | `miser-dlp::stream` SSE scanner, `gateway/src/dlp.rs` runtime/Sentiel sink, admin API, history/rollback, full-matrix e2e harness |
| Phase 3 | #99 | `entropy_secret`, allowlists, `miser-evals --dlp` simulator, admin simulate, phase-3 e2e scenarios |
| Verification | | `formal/lean`, span/allowlist/zero-length fixes and regression tests |
| Per-policy DLP | #143 | Governing modes, shadow evaluation, bounded streams, trusted restoration, signed approvals |
| Local Presidio | #144 | Unix-socket analyzer, policy-selected entities, synthetic precision/recall and latency benchmarks |

Key source files:

- `crates/miser-dlp/src/lib.rs` - policy model, detectors, scanning, redaction
- `crates/miser-dlp/src/stream.rs` - SSE reassembly and sanitized replay
- `crates/miser-types/src/lib.rs` - DLP config types
- `crates/miser-gateway/src/dlp.rs` - hot runtime, history, Sentiel sink
- `crates/miser-gateway/src/main.rs` - request/output integration, admin API
- `crates/miser-gateway/src/validate.rs` - startup validation
- `crates/miser-gateway/src/metrics.rs` - DLP metrics
- `crates/miser-gateway/tests/dlp_e2e.rs` - process-level harness
- `crates/miser-evals/src/dlp.rs` - offline simulator
- `formal/lean/` - Lean 4 model and proofs
