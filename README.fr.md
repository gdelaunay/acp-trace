# acp-trace

*[English](README.md)*

Une [extension ACP](https://github.com/gdelaunay/acp-extensions/blob/main/spec.fr.md) de niveau `read` : où passe le temps dans chaque session de chaque agent ACP, sous forme de spans écrits dans des fichiers JSONL et, en option, exportés vers OpenTelemetry. Un seul binaire, sans SDK.

## Spans

Une trace par session :

| Span | De → à | Attributs |
|---|---|---|
| `acp.session` (racine) | `session/new`, `fork`, `load` ou `resume` → `session/close` ou fin de connexion | `acp.session.id`, `acp.session.origin`, `acp.session.forked_from`, `acp.protocol.version`, `acp.model`, `acp.context.used`/`size`, `acp.cost.amount`/`currency` |
| `acp.turn` | `session/prompt` (ou `state_update` `running`) → fin du tour | `acp.stop_reason`, `acp.usage.*` (tokens, quand l'agent les donne), `acp.turn.first_text_ms` |
| `acp.tool_call` | première apparition de l'appel d'outil → `completed` ou `failed` | `acp.tool.kind`, `acp.tool.status` |
| `acp.permission` | `session/request_permission` → sa réponse | `acp.permission.outcome` (`allow_once`, `reject_always`…, `cancelled`) |

Le nom de service est l'agent, tel qu'il se nomme dans `initialize`. Un span encore ouvert à la fin de sa session reçoit `acp.incomplete`. Aucun contenu n'est enregistré : ni prompts, ni messages, ni titres ou arguments d'outils.

L'extension lit les fins de tour v1 et v2 (réponse à `session/prompt`, `state_update` `idle`) : elle trace donc aussi si elle est attachée en cours de connexion. Elle voit le flux tel que livré (spec §7.1) : après interception, messages des autres extensions compris. Les copies ne portent pas leur auteur : une permission accordée par une extension `act` ressemble à une permission accordée par l'utilisateur. Les temps sont pris à l'arrivée des copies, une fraction de milliseconde après les messages.

## Configuration

| Variable | Défaut | Effet |
|---|---|---|
| `ACP_TRACE_DIR` | `~/.acp-trace` | Où vont les fichiers JSONL : un par connexion, un span par ligne. Ils ne sont jamais supprimés : à nettoyer au besoin |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | non définie | Exporte aussi vers cet endpoint OTLP/HTTP (`http://` seulement, sans adresse IPv6 littérale), sur `<endpoint>/v1/traces` |

L'export tourne en arrière-plan avec une file bornée : si le collector est absent ou lent, des spans sont perdus et le flux continue à son rythme.

## Tableau de bord Grafana

`grafana/acp-trace.json` : sessions, tours, appels d'outils, tokens de sortie, coût, durée des tours, délai avant le premier texte, durée des outils par type, raisons d'arrêt, issues des permissions, et un tableau des sessions avec un lien vers leur trace. Il lit Tempo (métriques TraceQL). Tout dans un seul conteneur :

```bash
docker run --rm -p 3000:3000 -p 4318:4318 grafana/otel-lgtm
# OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
# http://localhost:3000 (admin / admin), Dashboards > New > Import > grafana/acp-trace.json
```

## Installation

```bash
cargo install --git https://github.com/gdelaunay/acp-trace   # ~/.cargo/bin/acp-trace
```

Des archives précompilées sont jointes à chaque release `v*` : Linux (statique, musl) et Windows.

Depuis un clone : `cargo build --release` (`target/release/acp-trace`), `cargo test`. Rust 1.88 ou plus récent.

Le client lance `acp-trace` avec `ACP_EXTENSION_AGENT_PORT` défini (spec §6.2). Manifeste : `acp-extension.json`.

## Licence

MIT
