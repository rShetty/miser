# Miser

Miser is an open-source, Rust-based AI gateway that intelligently routes
OpenAI-compatible requests to the optimal model through OpenRouter. Powered by
[Jev](https://typesafe.ai/blog/introducing-system-one-models-and-jev)
(TypeSafe's System One evaluation model), Miser classifies each request's
complexity tier and routes it to the cheapest capable model.

<p align="center">
  <img src="./docs/icon.svg?v=2" alt="Miser cost-saving AI gateway" width="220">
</p>

## Why Miser

- **Routing accuracy**: 89.7% exact / 100% adjacent tier accuracy on the
  116-case held-out corpus, with 6.9% under-routing (vs 32% for OpenRouter
  Auto).
- **Output quality**: 0.97 mean quality (90% pass) vs 0.90 (70% pass) for
  OpenRouter Auto on the completion-quality benchmark.
- **Cost**: ~43% cheaper than always using the strongest fixed model, with
  ~$0.05 per 1,000 Jev classifications; most requests route to free models.
- **Built-in controls**: inline data-loss prevention (DLP), exact and semantic
  caching, quality-gate escalation, budgets/quotas, per-key policies, and
  hot-reloadable admin configuration.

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

Get a Jev API key from the [TypeSafe Console](https://console.typesafe.ai/) (or
a [Vercel AI Gateway](https://vercel.com/ai-gateway/models/jev) key), then:

```bash
cp config/miser.env.example .env
echo "JEV_API_KEY=<your-key>" >> .env      # classifier
export OPENROUTER_API_KEY=sk-or-...       # upstream models
cargo run -p miser-gateway -- --config config/miser.toml
```

Or one-shot with the bundled script (loads repo `.env`, builds, starts in
background):

```bash
./start_server.sh
curl http://localhost:8787/health/live
```

Prefer zero-setup? `classifier.mode = "heuristic"` needs no key at all.

For keys, admin API, agent wiring (OpenCode, OMP, OpenAI-compatible clients),
and troubleshooting, follow the [Install Guide](./docs/SETUP.md).

## Endpoints

- `POST /v1/chat/completions`
- `GET /v1/models`
- `GET /health/live`
- `GET /health/ready`
- Admin endpoints (API keys, DLP policies, catalog, audit, metrics): see
  [Authentication](./docs/AUTH.md), [DLP](./docs/DLP.md), and the
  [Operations Runbook](./docs/OPERATIONS.md).

## Deployment

The included `Dockerfile` creates a non-root image. `deploy/miser.service`
provides a hardened systemd unit. Copy `config/miser.toml` and a mode-600
environment file containing `OPENROUTER_API_KEY` to the server. See the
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
