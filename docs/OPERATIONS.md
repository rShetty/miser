# Operations Runbook

## Service

```bash
systemctl status miser
journalctl -u miser -n 100 --no-pager
systemctl restart miser
curl -fsS http://127.0.0.1:8787/health/live
curl -fsS http://127.0.0.1:8787/health/ready
```

## Classifier (Jev) operations

Miser's default classifier is Jev, TypeSafe's System One evaluation model, reached at `https://api.typesafe.ai/v1/systemone` with model `jev-latest` (config: `[classifier.jev]`). Operationally it behaves like a dependency of the request path:

- **Key**: set `classifier.jev.api_key` or `JEV_API_KEY` in the service environment. Rotate the key in the TypeSafe Console, update the configuration or env file, and restart `miser`. Without a credential, the gateway logs what to set and falls back to the heuristic. A malformed credential fails startup; a well-formed credential rejected by the endpoint causes fallback and a warning when first used.
- **Detecting fallback**: check `x-miser-judge` on every chat completion response, `x-miser-classifier` on fresh completions, and the gateway log. `heuristic` in Jev mode can indicate a disabled endpoint, bad or missing credentials, insufficient remaining budget, a timeout, or a failed or malformed provider response.
- **Timeout**: `[classifier.jev].timeout_ms` is 3000 in the shipped config. Measure classifier-only latency with the evaluator and compare it with request and upstream latency. The gateway does not expose a per-stage timing header.
- **Cost**: the evaluator estimates `classification_cost_usd` from provider token counts and its `--price-in` / `--price-out` settings. Estimates are not an invoice and exclude any separate quality or equivalence judge calls.

## Metrics

`/metrics` requires a bearer credential. Set `MISER_METRICS_KEY` to a unique
secret of at least 32 bytes and restart the gateway. This key cannot access
other routes; prefer it over the admin key, which also permits scraping.
Keep the scrape path private at the reverse proxy.

```bash
curl -fsS -H "Authorization: Bearer $MISER_METRICS_KEY" http://127.0.0.1:8787/metrics
```

| Metric | Labels | Meaning |
| --- | --- | --- |
| `miser_requests_total` | `route`, `status` | Requests by route and HTTP status code |
| `miser_request_duration_seconds` | `route` | Request latency histogram |
| `miser_tier_requests_total` | `tier` | Requests served per effective classification tier |
| `miser_cache_hits_total` / `miser_cache_misses_total` | — | Exact-match response cache outcomes |
| `miser_quality_escalations_total` | — | Quality-gate escalations, separate from pre-flight floor changes |
| `miser_judge_calls_total` | `kind`, `outcome` | Dispatched quality and equivalence calls, including failures and cancellations |
| `miser_judge_skips_total` | `kind`, `outcome` | Configured judge calls skipped for missing key, input limit, missing price, or budget |
| `miser_tier_floors_total` | — | Initial tiers raised by pre-flight floors (tools, low confidence, structured output, agentic task, tool history) |
| `miser_upstream_errors_total` | — | Failed or errored upstream provider responses |

Scrape example for Prometheus:

```yaml
scrape_configs:
  - job_name: miser
    authorization:
      credentials_file: /etc/prometheus/miser-scrape-key
    static_configs:
      - targets: ["127.0.0.1:8787"]
```

Store only the scrape key in `credentials_file`, readable by the Prometheus
service account and not by other users. `/health/live` and `/health/ready`
remain unauthenticated for probes.

Alert suggestions: sustained `rate(miser_upstream_errors_total[5m]) > 0`, 5xx share of `miser_requests_total` above 1%, and p99 `miser_request_duration_seconds` above the request timeout.

## API key store

The systemd deployment stores keys in `/var/lib/miser/keys.json`. See
[Authentication](./AUTH.md) for the standalone default and legacy migration.
Back up the store with restricted permissions; do not commit it.

Keys support an optional `expires_at` (Unix seconds) set at creation time via `POST /admin/keys`; validation rejects expired keys with `403 API key expired`. To rotate a key, call `POST /admin/keys/{id}/rotate` with the admin key: the response contains the new secret exactly once and the previous secret stops working immediately (owner, quotas, tier allowlist and expiry are preserved).

`monthly_budget_usd` caps estimated admissions per process and UTC calendar
month. Configure input and output rates in USD per million tokens, keyed by
upstream model. The shipped rates are a snapshot of [OpenRouter pricing](https://openrouter.ai/api/v1/models)
for the shipped pins; review them if you change models or providers. For example:

```toml
[model_prices."openai/gpt-4.1-mini"]
input_usd_per_million = 0.40
output_usd_per_million = 1.60
```

The root `price_per_1k_usd` is an optional, positive blended fallback for models
without a table entry, including catalog failover models. If no prices are
configured, the admin API rejects new budget settings. A capped key cannot
forward to an unpriced model: it receives `503 budget_pricing_unavailable`.

For each generation attempt, Miser reserves one input token per UTF-8 JSON
byte of the prompt and schemas, plus chat-template headroom, and the effective
output limit for every choice. Attachments (including image URLs) and plugins
are rejected for capped keys because their billed tokens cannot be inferred
from the request bytes. If the projected charge, including in-flight
reservations, does not fit, Miser returns `402` without forwarding. A quality
retry reserves and settles separately.

[OpenRouter's `usage.cost`](https://openrouter.ai/docs/cookbook/administration/usage-accounting)
sets the settled charge in both the budget and usage report, including in
streams. If cost is absent, Miser uses the configured rates and falls back to
the reservation counts only for missing token counts. The text reservation is
conservative, not a provider guarantee. If a provider bills more than reserved,
new admissions stop while settled charges plus pending reservations are at or
above the cap. Within a process, the excess can grow only by the unreserved
portion of costs for attempts admitted before the cap was crossed, including
the attempt that crossed it. The global concurrency limit bounds how many
attempts are in flight; it cannot bound how much the provider charges for an
individual attempt.

Reservations are refunded on upstream rejection or failure before response
headers. A restart resets the cap counter; the persistent usage ledger is for
reporting, not enforcement. The cap is not a provider-side spending limit.

### Jev judge accounting

Every gateway Jev call, including classification, cascade verification,
quality scoring and semantic equivalence, reserves against the same key budget
as generation. Configure `model_prices` (USD per million tokens) for each active
Jev model or set `price_per_1k_usd`; the gateway rejects active unpriced Jev
configuration at startup. The shipped [`jev-latest` rate](https://typesafe.ai/pricing)
is for TypeSafe direct; check the rate for other endpoints. Remote gateway Jev
classification and verification require `classifier.engine = "rust"`.

Usage settles against the provider's reported cost, or token usage and the
configured rates. A provider rejection with no reported usage releases the
reservation. A cancellation, unknown call outcome, or successful reply without
usage keeps the estimate. `judge_calls` in `/admin/usage/summary` counts each
individual call separately from completions; token and cost totals include
judges even if generation fails or is not needed.

Every chat completion response, including stream headers, cache hits, errors
and DLP blocks, carries `x-miser-judge`:

- `judged`: a remote verdict was received; it need not be a passing verdict.
- `degraded`: at least one intended verdict was unavailable or skipped. The
  classifier or quality gate uses local checks, and unavailable semantic
  equivalence is treated as a cache miss.
- `not-run`: no remote verdict was needed or reached, as with an exact cache
  hit or an input blocked before evaluation.

Prompts over 3,000 characters are not sent for quality scoring or equivalence.
Check judge call and skip counters to distinguish provider failures from local
limits.

## Availability limits

The gateway holds a global `concurrency_limit` slot (default 64) until a live
response stream finishes or the client disconnects. Streaming requests also
hold a per-key `max_streams_per_key` slot (default four); additional streams for
that key receive `429`. Global admission queues within `request_timeout_ms`.
Authentication is checked first, and public health endpoints do not need a slot.

`max_buffered_response_bytes` defaults to 4 MiB for completion and upstream
error bodies and applies even when DLP is off. The gateway returns
`502 upstream_response_too_large` when a body exceeds that cap; a lower DLP wire
limit keeps its existing DLP error. Exact and semantic caches each retain at
most 32 MiB of charged contents plus their existing entry count and TTL limits.
Entries larger than a cache's budget are not stored.

Client `model` and `user` labels longer than 256 UTF-8 bytes return `400`.
Session identities are fixed-size and scoped to the authenticated key. Usage
keeps the active `MISER_USAGE_FILE` and one `.1` sibling, 32 MiB each. Reports
such as `window=all` include retained history, not lifetime history. Export
larger existing ledgers before upgrading if you need their older records.

When the Sentiel audit sink is enabled, its canonical spool retains up to
4 MiB of newline-delimited events (64 KiB per record); replay may temporarily
use another 4 MiB. Live delivery proceeds during replay. Overflow drops the
new record rather than discarding retained backlog, and increments
`miser_dlp_events_dropped_total`. A restart during replay can resend records
that were already acknowledged.

The opt-in Blood classifier requires an absolute `classifier.blood_lib` path
or, when omitted, `MISER_BLOOD_CLASSIFIER_LIB`. Miser does not search working
or source directories. The optional `classifier.blood_lib_sha256` pins the
file contents; restart when changing the library or its pin. Keep the library
and parent directories under trusted operator control: it runs native code
in process. Calls use four process-wide native slots; a timeout does not
free a slot until the native call returns.

## Request extensions

The selected tier model and `[provider.provider_preferences]` are operator
controls. Client-supplied `provider`, `models`, `route`, and other unknown
or unsupported top-level extensions are dropped. Standard sampling, function
calling, structured output, and streaming options remain available.

Set `allowed_client_extensions` under `[provider]` to opt into named extensions:

| Extension | Behavior |
| --- | --- |
| `n` | A single completion is supported by default. Opt in to allow up to four; the reservation includes the output cap for each choice. Multi-choice requests skip the semantic cache and quality retry. |
| `plugins` | The shipped config allows only OpenRouter's `file-parser` with an explicit `native`, `cloudflare-ai`, or `mistral-ocr` engine. Other plugins are not supported. |

Requests from keys with a monthly budget cannot use plugins or media attachments,
including PDFs, because their upstream charges cannot be reserved from a text-token
estimate. An uncapped key can still use the [inline PDF workflow](./DLP.md#inline-pdf-attachments).

## Deployment

The deployment workflow runs on pushes to `main` and can also be dispatched
manually. It builds on the VPS, installs binaries and config, restarts
systemd, and checks liveness. It updates `OPENROUTER_API_KEY` in
`/etc/miser/miser.env` and preserves other existing settings; provision
`MISER_ADMIN_KEY` and `JEV_API_KEY` separately.

For a manual systemd deployment, install the binary at
`/usr/local/bin/miser-gateway`, the config at `/etc/miser/miser.toml`, and the
[unit](../deploy/miser.service) in the systemd unit directory. Use a mode-600
`/etc/miser/miser.env` and a `/var/lib/miser` state directory writable by the
`miser` service account. Set an independent `MISER_ADMIN_KEY` before the first
boot; an upstream key by itself cannot start the gateway. For Docker, supply
both keys with `--env-file` using a private file. The service and container run from
`/var/lib/miser` and default `MISER_KEYS_FILE` to `keys.json` there. The
relative catalog snapshot path is resolved from that directory;
`MISER_CATALOG_FILE` can override it. For the container, mount a volume
writable by UID 10001 at `/var/lib/miser` if state must survive replacement.

Required GitHub secrets:

- `VPS_HOST`
- `VPS_USER`
- `VPS_SSH_KEY`
- `TS_OAUTH_CLIENT_ID`
- `TS_OAUTH_SECRET`
- `OPENROUTER_API_KEY`

Optional production environment variable in GitHub Actions: `MISER_DLP_MODE`
(`off`, `monitor`, or `enforce`). It overrides only `[dlp].mode` in the
installed config. Set it when changing the live mode so later deployments
preserve the production choice without changing the shipped defaults.

### Persistent DLP configuration

The deploy workflow replaces `/etc/miser/miser.toml` with the shipped config
plus the optional global mode override. It does not install Presidio or carry
forward edits to policy tables. Keep production policy settings in an
operator-managed startup config or in a validated overlay outside the deploy
checkout; point the service at the resulting config with a systemd drop-in.
Keep the sidecar unit and its private `MISER_DLP_NLP_SOCKET` setting in managed
service configuration. For [opt-in PDF inspection](DLP.md#inline-pdf-attachments),
set `MISER_DLP_PDF_WORKER=/usr/local/bin/miser-pdf-worker` in the gateway's
managed environment. Deployment installs the worker but does not enable it.
Make the prior policy version recoverable without
removing policy names that keys still reference.

After every deploy or restart, check `GET /admin/dlp` for the effective modes
and shadows and compare key bindings in `GET /admin/keys`. The deploy
liveness check does not prove analyzer availability or policy coverage.
Verify both allowed and blocked traffic, and verify at least one analyzer
finding with a synthetic request. Use the [DLP rollout and probes](DLP.md#14-operational-runbook)
for the policy example and expected outcomes. Restrict `/metrics` to operators.

### Optional PDF OCR worker

The standard deploy neither installs the local OCR add-on nor enables OCR in
any policy. On a Linux systemd host with `uv` and a system CPython 3.12 or 3.13,
install the worker from the same checkout as the gateway. Use a root-managed
install directory; the socket-activated worker runs as a separate, unprivileged
user with no network access or gateway credentials. Its runtime files are
public dependencies and language data: the worker must be able to traverse the
Python environment and read the language files. Keep gateway secrets separate.

From the repository root, as an administrator:

```bash
install -d -m 0755 /opt/miser-pdf-ocr
install -m 0644 addons/pdf-ocr/{ocr.py,worker.py,pyproject.toml,uv.lock} /opt/miser-pdf-ocr/
(
  umask 022
  uv sync --project /opt/miser-pdf-ocr --locked --no-dev --no-managed-python --python /usr/bin/python3
  addons/pdf-ocr/fetch-tessdata.sh /opt/miser-pdf-ocr/tessdata
)
install -m 0644 deploy/{miser-pdf-ocr.socket,miser-pdf-ocr@.service} /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now miser-pdf-ocr.socket
```

Set both paths in the managed gateway service environment, for example with
`systemctl edit miser.service`:

```ini
[Service]
Environment=MISER_DLP_PDF_WORKER=/usr/local/bin/miser-pdf-worker
Environment=MISER_DLP_PDF_OCR_SOCKET=/run/miser-pdf-ocr.sock
```

Restart the gateway and check readiness. Neither variable changes policy by
itself, and an active socket or ready gateway does not prove the worker can run.

```mermaid
flowchart TD
    Worker["Configure the text worker and start the OCR socket"] --> Pilot["Opt one test key into a monitor shadow"]
    Pilot --> Gate{"Do selectable and scanned probes produce expected findings?"}
    Gate -->|"No"| Repair["Diagnose worker or policy before widening"]
    Repair --> Pilot
    Gate -->|"Yes"| Persist["Persist the reviewed monitor policy and worker paths"]
    Persist --> Repeat["Restart, check effective bindings, and repeat probes"]
```

The pilot shadow sets `pdf_attachments = true` and `pdf_ocr = true`. Use the
[inline PDF probes](DLP.md#verify-inline-pdfs); HTTP `200` alone is not success.
Widen observation without changing governing rules or bindings, and keep the
startup overlay outside the deploy checkout. Test both blocks and worker
failure with an isolated key before switching any policy to enforcement.

For rollback, remove `pdf_ocr` from live and startup policies before stopping
the worker. With `pdf_attachments` still enabled, text-only enforcement can
reject raster-only PDFs. Remove both flags to stop PDF inspection entirely.

If a scan is allowed but no OCR finding appears, check for
`pdf_ocr_inspection_failed` and inspect `journalctl -u 'miser-pdf-ocr@*.service'`.
A `Permission denied` launching Python can mean the virtual environment was
created with a restrictive umask. Correct the worker environment; do not
make the gateway's credentials readable to the worker.

## Failure diagnosis

### Production deployment fails before SSH

If `Connect to tailnet` reports an expired peer node key, reauthenticate the
VPS with `sudo tailscale up --force-reauth` from a console or an existing SSH
path that does not depend on Tailscale. Verify the node is online before
retrying deployment. Do not open a public SSH route just to pass the ping.
Two consecutive failed production deploy attempts open one GitHub incident;
failures in build or security checks that skip deployment do not count.

### Service will not start

```bash
journalctl -u miser -n 50 --no-pager -o cat
systemctl cat miser
```

Check TOML validity, all five required tier routes, probability thresholds
between 0 and 1, environment-file permissions, and the binary architecture.
Provider, classifier, and Sentiel base URLs must not contain a query or
fragment; the gateway appends endpoint paths to base URLs.

### Requests return 401

Verify the gateway bearer key expected by the client. Provider authentication is separate and is not the client gateway key.

### Requests return 502

Check OpenRouter availability, provider key validity, configured model slugs, provider allowlists, and upstream response errors. Do not print the provider key while debugging.

### Latency is high

Compare heuristic classification latency with local/cloud classifier latency. On a small CPU VPS, avoid a large generative local model in the synchronous path. Reduce classifier timeout, disable local LLM, or use a compact classifier service.

### Cost is high

Inspect selected tier/model headers and OpenRouter activity. Check for low-confidence floors and quality retries, and look up actual prices for the configured tier models. `provider.sort = "price"` orders providers for the chosen model; it does not change which model is routed. Add representative production prompts to the evaluation corpus before changing thresholds.

## Backups and rollback

Keep the last known-good binary, configuration, and commit reference. Roll back by installing the previous binary/config pair and restarting `miser`. Never back up environment files to source control or world-readable storage.

## Capacity

Monitor CPU, memory, open file descriptors, upstream latency, and active requests. Scale horizontally behind a TLS reverse proxy when one VPS is insufficient. Keep model selection and classifier policy identical across replicas. Caches,
sessions, and quota enforcement are per process; separate replicas do not
combine their allowance into a global cap.

## Supply chain

- The deployment workflow pins its top-level action references to commit SHAs; the separate verification workflow also uses version tags and branches.
- An SBOM (SPDX JSON) is generated per run via `cargo sbom` and uploaded as a workflow artifact (`miser-sbom-spdx`).
- Artifact promotion plan: near-term goal is building the release binary in CI, generating its SBOM, signing it (cosign keyless), and promoting that exact artifact to the VPS instead of building ad hoc on the host. Until then, the VPS build is reproducible via the committed `Cargo.lock` (`--locked`).
