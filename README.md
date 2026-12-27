# Miser

Miser is an open-source, Rust-based AI gateway that intelligently routes
OpenAI-compatible chat requests through OpenRouter. Powered by
[Jev](https://typesafe.ai/blog/introducing-system-one-models-and-jev)
(TypeSafe's System One evaluation model), Miser classifies request complexity
and routes to the model configured for that tier. Optional catalog routing can
select cheaper eligible models.

<p align="center">
  <img src="./docs/icon.svg?v=2" alt="Miser cost-saving AI gateway" width="220">
</p>

## Why Miser

- **Routing accuracy**: one measured Jev run achieved 89.7% exact and 100%
  adjacent tier accuracy on 116 held-out cases, with 6.9% under-routing.
- **Output quality**: a historical 10-case benchmark scored Miser at 0.97 mean
  quality (90% pass) vs 0.90 (70% pass) for OpenRouter Auto. Results vary by
  workload and tier models.
- **Cost**: routing can reduce spend versus a strong fixed model. One Jev
  classification benchmark estimated ~$0.05 per 1,000 classifications.
- **Built-in controls**: inline data-loss prevention (DLP), exact and semantic
  caching, quality-gate escalation, budgets/quotas, per-key policies, and
  hot-reloadable DLP policies. DLP and semantic caching are off by default.

Full results and methodology: [Benchmarks](./docs/BENCHMARKS.md),
[Quality](./docs/QUALITY.md), and [Evaluation Methodology](./docs/EVALUATION.md).

## Documentation

- [Documentation index](./docs/README.md)
- [Install Guide (copy-paste)](./docs/SETUP.md)
- [Architecture and runtime behavior](./docs/ARCHITECTURE.md)
- [Routing](./docs/ROUTING.md)
- [Data-Loss Prevention (DLP)](./docs/DLP.md)
- [Authentication and API keys](./docs/AUTH.md)
- [Benchmarks](./docs/BENCHMARKS.md)
- [Quality benchmarks](./docs/QUALITY.md)
- [Evaluation Methodology](./docs/EVALUATION.md)
- [High-Level Design](./docs/HLD.md) · [Low-Level Design](./docs/LLD.md)
- [Security Model](./docs/SECURITY.md) · [Operations Runbook](./docs/OPERATIONS.md)
- [Ecosystem and addons](./docs/ECOSYSTEM.md)
- [Formal specification](./docs/SPEC.md)

## Quick start

Get an OpenRouter API key and, for Jev classification, a key from the
[TypeSafe Console](https://console.typesafe.ai/). A
[Vercel AI Gateway key](https://vercel.com/ai-gateway/models/jev) requires
changing the endpoint settings as described in the install guide.

```bash
export OPENROUTER_API_KEY='replace-with-your-openrouter-key'
export JEV_API_KEY='replace-with-your-typesafe-key'
export MISER_ADMIN_KEY="$(openssl rand -hex 32)"
# Keep the local listener private.
sed 's/^host = "0.0.0.0"/host = "127.0.0.1"/' config/miser.toml > miser.local.toml
cargo run -p miser-gateway -- --config miser.local.toml
```

In another terminal, run `curl -fsS http://127.0.0.1:8787/health/live`. The
binary reads the process environment, not `.env` itself. To persist credentials,
issue client keys, or use `./start_server.sh` (which sources `.env` and requires
an existing key-store file), follow the install guide.

`classifier.mode = "heuristic"` needs no classifier key; OpenRouter still
requires its provider key.

For keys, admin API, agent wiring (OpenCode, OMP, OpenAI-compatible clients),
and troubleshooting, follow the [Install Guide](./docs/SETUP.md).

## Endpoints

- `POST /v1/chat/completions`
- `GET /v1/models`
- `GET /health/live`
- `GET /health/ready`
- `GET /metrics`
- Admin endpoints (API keys, DLP policies, catalog, audit, usage): see
  [Authentication](./docs/AUTH.md), [DLP](./docs/DLP.md), and the
  [Operations Runbook](./docs/OPERATIONS.md).

## Deployment

The included `Dockerfile` creates a non-root image. `deploy/miser.service`
provides a hardened systemd unit. Set up the config, mode-600 environment
file, and writable state directory before starting it. See the
[Operations Runbook](./docs/OPERATIONS.md) for deployment, backups, and failure
diagnosis.

## Development

```bash
cargo fmt --all
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## Prototype

The original Bun/TypeScript prototype is preserved under
`prototypes/typescript` for comparison and migration reference.

## License

MIT
