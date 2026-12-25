# Authentication and API keys

API key storage, admin-key operations, and client wiring for [PERSON_NAME].

## Authentication

Miser supports API key authentication for all `/v1/` endpoints. Keys are created via the admin API and stored as SHA-256 hashes in `/var/lib/miser/keys.json`.

> **Migration note:** earlier releases computed key hashes with a non-standard FNV-based digest while the docs claimed SHA-256. As of this release keys are hashed with real SHA-256, which **invalidates every hash already stored in `keys.json`**. Existing stored entries can no longer match incoming keys, so the store must be regenerated: delete `/var/lib/miser/keys.json` (or remove its entries), issue new keys via `POST /admin/keys`, and redistribute them to clients.

### Admin API

Set `MISER_ADMIN_KEY` in `/etc/miser/miser.env`:

```bash
MISER_ADMIN_KEY=miser_admin_<your-secret>
```

Create a user API key:

```bash
curl -X POST https://miser.rajeev.me/admin/keys \
  -H "Authorization: Bearer miser_admin_<your-secret>" \
  -H "Content-Type: application/json" \
  -d '{"owner": "your-name"}'
```

List keys:

```bash
curl https://miser.rajeev.me/admin/keys \
  -H "Authorization: Bearer miser_admin_<your-secret>"
```

Delete a key:

```bash
curl -X DELETE https://miser.rajeev.me/admin/keys/{key_id} \
  -H "Authorization: Bearer miser_admin_<your-secret>"
```

### Using API keys

```json
{
  "provider": {
    "miser": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "Miser Gateway",
      "options": {
        "baseURL": "https://miser.rajeev.me/v1",
        "apiKey": "miser_<your-key>"
      },
      "models": { "auto": { "name": "Miser Auto" } }
    }
  },
  "model": "miser/auto"
}
```

Keys are validated on every request using constant-time hash comparison. The raw key is returned only once at creation time.

