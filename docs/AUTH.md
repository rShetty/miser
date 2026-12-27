# Authentication and API keys

API key storage, admin-key operations, and client wiring for Miser.

## Authentication

`POST /v1/chat/completions` accepts a gateway API key or the shared admin
key. Use the admin key only for administration and operator smoke tests;
clients should use their own keys. Completions always require authentication,
even on loopback. Startup requires either a non-blank admin key or a store with
an active, unexpired client key. Set `MISER_ADMIN_KEY` on a fresh install to
create the first client key. If the last client key is revoked and no admin
key is configured, completions remain locked until an operator provisions
credentials. `/v1/models` accepts the same client or admin bearer key as
completions. Admin routes require the admin key, except the dedicated DLP
proposal roles. `/metrics` requires the [scrape key or admin key](./OPERATIONS.md#metrics);
`/health/live` and `/health/ready` remain public.

Authentication runs before request body parsing. For a given credential role,
Miser limits failed or pending guesses to 16 per TCP peer IP and 256 across
all peers per 60-second window. Exceeding the limit returns `429` with
`Retry-After`. Miser does not trust forwarding headers; behind a reverse proxy,
clients share its peer limit. Restrict operator routes at the proxy and apply
per-client throttling there if needed.

Keys are stored as SHA-256 hashes. Set `MISER_KEYS_FILE` to select the store;
the standalone binary defaults to `/etc/miser/keys.json`, while the service
uses `/var/lib/miser/keys.json`. The gateway must be able to write the store
and its directory to create, rotate, or delete keys.

> **Legacy migration:** stores from versions that used FNV-based key hashes
> do not match current credentials. Back up the legacy store and reissue
> those keys. Existing SHA-256 stores do not need this migration.

### Admin API

Set `MISER_ADMIN_KEY` in `/etc/miser/miser.env`. Use a separate secret of at
least 32 bytes; generate one with `openssl rand -hex 32`.

```bash
MISER_ADMIN_KEY='replace-with-your-admin-secret'
```

Create a user API key:

```bash
curl -fsS -X POST http://127.0.0.1:8787/admin/keys \
  -H "Authorization: Bearer $MISER_ADMIN_KEY" \
  -H "Content-Type: application/json" \
  -d '{"owner": "your-name"}'
```

List keys:

```bash
curl -fsS http://127.0.0.1:8787/admin/keys \
  -H "Authorization: Bearer $MISER_ADMIN_KEY"
```

Delete a key:

```bash
curl -fsS -X DELETE "http://127.0.0.1:8787/admin/keys/$KEY_ID" \
  -H "Authorization: Bearer $MISER_ADMIN_KEY"
```

### Using API keys

```json
{
  "provider": {
    "miser": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "Miser Gateway",
      "options": {
        "baseURL": "http://127.0.0.1:8787/v1",
        "apiKey": "miser_<your-key>"
      },
      "models": { "auto": { "name": "Miser Auto" } }
    }
  },
  "model": "miser/auto"
}
```

Set `KEY_ID` from the list response to delete a key. The examples assume you
have exported `MISER_ADMIN_KEY` and are reaching a local gateway. The raw
client key is only returned when creating or rotating it. See
[Operations](./OPERATIONS.md#api-key-store) for rotation, expiration, and quotas.

