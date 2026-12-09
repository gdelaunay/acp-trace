# acp-trace

*[Français](README.fr.md)*

An [ACP extension](https://github.com/gdelaunay/acp-extensions/blob/main/spec.en.md) at the `read` level: where the time goes in every session of every ACP agent, as spans written to JSONL files and, optionally, exported to OpenTelemetry. A single binary, no SDK.

## Spans

One trace per session:

| Span | From → to | Attributes |
|---|---|---|
| `acp.session` (root) | `session/new`, `fork`, `load` or `resume` → `session/close` or connection end | `acp.session.id`, `acp.session.origin`, `acp.session.forked_from`, `acp.protocol.version`, `acp.model`, `acp.context.used`/`size`, `acp.cost.amount`/`currency` |
| `acp.turn` | `session/prompt` (or `state_update` `running`) → end of turn | `acp.stop_reason`, `acp.usage.*` (tokens, when the agent reports them), `acp.turn.first_text_ms` |
| `acp.tool_call` | first sight of the tool call → `completed` or `failed` | `acp.tool.kind`, `acp.tool.status` |
| `acp.permission` | `session/request_permission` → its answer | `acp.permission.outcome` (`allow_once`, `reject_always`…, `cancelled`) |

The service name is the agent, as it names itself in `initialize`. A span still open when its session ends gets `acp.incomplete`. No content is recorded: no prompts, messages, tool titles or arguments.

The extension reads both ACP v1 and v2 turn ends (`session/prompt` response, `state_update` `idle`), so it also traces when attached mid-connection. What it sees is the flow as delivered (spec §7.1): after interception, including messages of other extensions. Copies carry no author: a permission answered by an `act` extension looks like one answered by the user. Times are taken when copies arrive, a fraction of a millisecond after the messages.

## Configuration

| Variable | Default | Effect |
|---|---|---|
| `ACP_TRACE_DIR` | `~/.acp-trace` | Where JSONL files go: one per connection, one span per line. They are never deleted: clean up as needed |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | unset | Also exports to this OTLP/HTTP endpoint (`http://` only, no IPv6 literal), at `<endpoint>/v1/traces` |

The export runs in the background with a bounded queue: when the collector is absent or slow, spans are dropped and the flow goes on at its own pace.

## Grafana dashboard

`grafana/acp-trace.json`: sessions, turns, tool calls, output tokens, cost, turn duration, time to first text, tool call duration by kind, stop reasons, permission outcomes, and a table of sessions linking to their traces. It reads Tempo (TraceQL metrics). All in one container:

```bash
docker run --rm -p 3000:3000 -p 4318:4318 grafana/otel-lgtm
# OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
# http://localhost:3000 (admin / admin), Dashboards > New > Import > grafana/acp-trace.json
```

## Installing

```bash
cargo install --git https://github.com/gdelaunay/acp-trace   # ~/.cargo/bin/acp-trace
```

Prebuilt archives are attached to each `v*` release: Linux (static, musl) and Windows.

From a clone: `cargo build --release` (`target/release/acp-trace`), `cargo test`. Rust 1.88 or later.

The client launches `acp-trace` with `ACP_EXTENSION_AGENT_PORT` set (spec §6.2). Manifest: `acp-extension.json`.

## License

MIT
