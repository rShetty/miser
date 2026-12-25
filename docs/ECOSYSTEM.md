# Ecosystem and addons

Miser integrations with the wider AI governance ecosystem and optional UI addons.

## Ecosystem

Miser is part of the AI governance ecosystem governed through Governance Hub:

| Project | Role | Repo |
|---|---|---|
| **Hive** | Agent runtime & orchestration | [rShetty/hive](https://github.com/rShetty/hive) |
| **Patroclus** | Authorization infrastructure | [rShetty/patroclus](https://github.com/rShetty/patroclus) |
| **Relay** | MCP gateway & tool proxy | [rShetty/relay](https://github.com/rShetty/relay) |
| **Miser** | LLM cost optimization | [rShetty/miser](https://github.com/rShetty/miser) |
| **Sentiel** | Observability, DLP & compliance | [rShetty/sentiel](https://github.com/rShetty/sentiel) |
| **Aegis** | Network egress & attestation | [rShetty/Aegis](https://github.com/rShetty/Aegis) |
| **Argus** | Human/agent OIDC identity provider | [rShetty/argus](https://github.com/rShetty/argus) |
| **Forge** | Supply chain trust & package signing | [rShetty/forge](https://github.com/rShetty/forge) |
| **Governance Hub** | Unified admin console and sole product UI | [rShetty/governance-hub](https://github.com/rShetty/governance-hub) |

Hive agents can point their OpenRouter-compatible client at Miser. See
[Setup](./SETUP.md) for the gateway API address and client credentials.
Routing costs depend on the workload and configured models. Miser exposes
usage reports via its admin API; its optional Sentiel sink sends
[DLP finding metadata](./DLP.md#9-sentiel-integration).

See the [ecosystem documentation](https://github.com/rShetty/patroclus/blob/main/docs/ECOSYSTEM.md)
for the complete integration guide.

## Addons

Optional integrations for displaying miser routing info in other tools:

| Addon | Platform | Description |
|---|---|---|
| [miser-model](../addons/omarchy/miser-model/) | [Omarchy](https://omarchy.org/) | Status bar widget showing the model chosen for the last request, with tier color indicator and hover tooltip with full routing details |

