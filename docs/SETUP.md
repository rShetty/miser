# Install Miser with Jev Classification (copy-paste guide)

This guide runs Miser locally with **Jev** (TypeSafe System One) as the default
classifier. Send model `auto` to let Miser route; the shipped configuration maps
complexity tiers to fixed OpenRouter models. Replace the example secrets before
running the commands.

## 0. Prerequisites

```bash
cargo --version
git --version
openssl version
jq --version
lsof -v
```

Use a current stable Rust toolchain ([install Rust](https://rustup.rs/) if
needed). The commands below use Bash and `curl`; the startup script also
uses `lsof`.

You need two provider API keys:

| Key | Where to get it | Used for |
|---|---|---|
| `JEV_API_KEY` | [TypeSafe Console](https://console.typesafe.ai/) (direct, recommended) or [Vercel AI Gateway](https://vercel.com/ai-gateway/models/jev) | classifying prompts |
| `OPENROUTER_API_KEY` | [OpenRouter](https://openrouter.ai/keys) | the upstream models being routed |

## 1. Clone and build

```bash
mkdir -p ~/Work
git clone https://github.com/rShetty/miser.git ~/Work/miser
cd ~/Work/miser
cargo build --locked --release -p miser-gateway
```

## 2. Configure the environment

For a fresh checkout, create the repository `.env` sourced by the startup
script. Do not overwrite an existing `.env` or key store.

```bash
cd ~/Work/miser
umask 077
mkdir -p "$HOME/.config/miser"
if [ ! -e "$HOME/.config/miser/keys.json" ]; then
  printf '{"keys":[]}\n' > "$HOME/.config/miser/keys.json"
fi
if [ ! -e .env ]; then
  cp config/miser.env.example .env
  cat >> .env <<'EOF'
JEV_API_KEY=paste-your-typesafe-key
MISER_KEYS_FILE="$HOME/.config/miser/keys.json"
MISER_USAGE_FILE="$HOME/.config/miser/usage.jsonl"
MISER_AUDIT_FILE="$HOME/.config/miser/audit.jsonl"
EOF
  printf 'MISER_ADMIN_KEY=%s\n' "$(openssl rand -hex 24)" >> .env
fi
chmod 600 .env
```

Edit `.env` to replace `OPENROUTER_API_KEY` and `JEV_API_KEY` with your keys.
Set `host = "127.0.0.1"` at the top of `config/miser.toml` for local-only access;
the shipped config listens on all IPv4 interfaces. A fresh gateway refuses
to start without `MISER_ADMIN_KEY`. Completions always require authentication;
use a separate client key for everyday requests (step 3b).

For **TypeSafe direct** and OpenRouter, check both keys (expect `200`):

```bash
set -a; source .env; set +a
curl -s -o /dev/null -w 'jev: %{http_code}\n' https://api.typesafe.ai/v1/systemone \
  -H "Authorization: Bearer $JEV_API_KEY" -H "Content-Type: application/json" \
  -d '{"model":"jev-latest","state":{"request":"hi"},"questions":{"t":{"type":"choice","instructions":"tier?","criteria":{"trivial":"t","simple":"s","standard":"m","hard":"h","reasoning":"r"}}}}'
curl -s -o /dev/null -w 'openrouter: %{http_code}\n' https://openrouter.ai/api/v1/key \
  -H "Authorization: Bearer $OPENROUTER_API_KEY"
```

If the [OpenRouter key check](https://openrouter.ai/docs/api/api-reference/api-keys/get-current-api-key)
prints `401`, check that the credential is valid and
that the assignment contains only the key (no `openrouter` or `Bearer` prefix).
A sourced `.env` is shell syntax; an unquoted space after a value starts a
separate word and may cause the shell to try to execute part of the key.

For **Vercel AI Gateway**, skip the TypeSafe-direct curl check and set
`base_url = "https://ai-gateway.vercel.sh/v1"`, `path = "/evaluate"`, and
`model = "typesafe-ai/jev"` in both `[classifier.jev]` and `[quality.judge]`.
The judge uses `JEV_API_KEY` too unless configured with its own key.

## 3. Start the gateway

```bash
cd ~/Work/miser
./start_server.sh
curl -fsS http://127.0.0.1:8787/health/live
```

## 3b. Create an API key for your clients

Create a separate gateway bearer key for your clients:

```bash
cd ~/Work/miser && set -a && source .env && set +a
curl -fsS -X POST http://127.0.0.1:8787/admin/keys \
  -H "Authorization: Bearer $MISER_ADMIN_KEY" -H "Content-Type: application/json" \
  -d '{"owner":"local","client":"omp"}' | jq -r .key
# The full miser_… key is shown once. Store it in your client environment.
```

## 3c. Catalog routing (model selection)

The shipped `routing.mode = "fixed"` uses the configured `[tiers.*].model`
values. To opt into price-based pins, set `routing.mode = "catalog"` in
`config/miser.toml` and restart. It groups priced OpenRouter models into
bands and filters candidates by tool support, context length and price:

```bash
cd ~/Work/miser && set -a && source .env && set +a
# Fetch the catalog, re-partition, migrate pins (hysteresis-gated):
curl -s -X POST http://127.0.0.1:8787/admin/catalog/refresh \
  -H "Authorization: Bearer $MISER_ADMIN_KEY" | jq
# Inspect pins, active models, failover counters, tier split:
curl -s http://127.0.0.1:8787/admin/catalog \
  -H "Authorization: Bearer $MISER_ADMIN_KEY" | jq
```

See [Architecture](./ARCHITECTURE.md#catalog-routing) for refresh, failover,
and snapshot behavior.

## 4. Prove classification goes through Jev

For a fresh completion without an override, `x-miser-classifier: jev`
confirms Jev made the classification. Use a new prompt if the response is
cached, or see troubleshooting if the header says `heuristic`.

```bash
export MISER_API_KEY='paste-your-gateway-key-from-step-3b'
curl -fsSD - -o /dev/null http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $MISER_API_KEY" -H "Content-Type: application/json" \
  -d '{"model":"auto","messages":[{"role":"user","content":"explain database indexes"}]}' \
  | grep -iE 'x-miser-tier|x-miser-classifier'
```

Expect `x-miser-classifier: jev`. `x-miser-tier` shows the tier actually used,
which can differ from the classifier's tier after policy or quality checks.

## 5. (Optional) Verify classification quality

```bash
cd ~/Work/miser && set -a && source .env && set +a
scripts/classifier_benchmark.sh evals/classifier_cases.jsonl heuristic jev
```

This runs live Jev evaluations and incurs provider charges. See
[Evaluation Methodology](EVALUATION.md) for historical results and how to
interpret them; live accuracy is not a guaranteed threshold.

## 6. Point your coding agent at Miser (auto mode)

OpenCode — `~/.config/opencode/opencode.json` (`apiKey` is the gateway key
from step 3b):

```json
{
  "provider": {
    "miser": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "Miser Gateway",
      "options": {
        "baseURL": "http://127.0.0.1:8787/v1",
        "apiKey": "miser_…"
      },
      "models": { "auto": { "name": "Miser Auto" } }
    }
  },
  "model": "miser/auto"
}
```

OMP — `~/.omp/agent/models.yml` (export `MISER_API_KEY` before launching OMP;
OMP resolves environment variable names in `apiKey`):

```yaml
providers:
  miser:
    baseUrl: http://127.0.0.1:8787/v1
    api: openai-completions
    apiKey: MISER_API_KEY
    authHeader: true # send Authorization: Bearer <resolved key>
    models:
      - id: auto
        name: Miser Auto
        contextWindow: 65536 # set to a limit all of your routed models support
        maxTokens: 8192
```

Then launch `omp --model miser/auto` (check with `omp models find miser`).
Only **new** sessions pick this up — running sessions keep their startup
catalog.

For an enforcement or shadow-monitoring smoke test, use the [synthetic DLP
prompts](DLP.md#verify-from-omp) with the alias for the intended gateway.

Any OpenAI-compatible client works the same way: `baseURL` =
`http://127.0.0.1:8787/v1`, model `auto`, with your gateway key. Fresh requests
without an override are classified by Jev in the shipped configuration.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `x-miser-classifier: heuristic` under mode `jev` | missing/invalid key, endpoint down, timeout too tight | re-run the step-2 check, inspect `server.log`, raise `[classifier.jev].timeout_ms` (default 3000) |
| OpenRouter key check prints `401` or sourcing `.env` reports a shell error | invalid credential or malformed assignment | check the key and assign it without a prefix in `.env`, re-source, re-check |
| `MISER_KEYS_FILE` is not set or does not exist | missing `.env` setting or missing store file | follow step 2; do not overwrite an existing store |
| Gateway exits: "provider API key is required" | `OPENROUTER_API_KEY` not set | add it to `.env`, rerun `./start_server.sh` |
| Gateway exits: "gateway authentication is required" | No admin key or active, unexpired client key | Set `MISER_ADMIN_KEY` in `.env` or restore the intended `MISER_KEYS_FILE` |
| Gateway exits: configured admin or metrics key is too short | Operator credential is shorter than 32 bytes | Generate an independent replacement with `openssl rand -hex 32`, then update clients or scrapers |
| Port 8787 already in use | previous instance | `kill $(cat server.pid) && rm server.pid`, rerun `./start_server.sh` |
| 401 from typesafe.ai | key revoked or wrong surface | direct keys are TypeSafe Console keys; Vercel keys need `base_url = "https://ai-gateway.vercel.sh/v1"`, `path = "/evaluate"`, `model = "typesafe-ai/jev"` in `config/miser.toml` |

A missing or failing Jev key degrades classification to the built-in heuristic
rather than stopping the gateway. The classifier header on fresh completions
and the gateway log make this visible.

## What was installed

- `~/Work/miser` — the gateway (release binary at `target/release/miser-gateway`)
- `~/Work/miser/.env` — server credentials (never committed)
- `~/.config/miser/` — key store, usage ledger, and audit log
- `server.log`, `server.pid` in `~/Work/miser` — runtime artifacts
- From `~/Work/miser`, stop with `./stop_server.sh`; start again with `./start_server.sh`
