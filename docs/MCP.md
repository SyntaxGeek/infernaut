# MCP admin server

`infernaut-mcp` is a stdio [Model Context Protocol](https://modelcontextprotocol.io)
server that exposes gateway administration as agent tools. It is an adapter:
every tool is a thin call over the gateway's own HTTP admin API, the gateway
keeps no MCP session state, and model serving stays plain OpenAI/Anthropic
HTTP. If an agent can reach the gateway URL, it can administer it through
this server.

The wire implementation is a hand-rolled subset of MCP
[2025-06-18](https://modelcontextprotocol.io/specification/2025-06-18):
newline-delimited JSON-RPC 2.0 on stdio, supporting `initialize`,
`notifications/initialized`, `tools/list`, `tools/call`, and `ping`. No
server-initiated requests, no notifications, no batching (removed in
2025-06-18; it is rejected with a JSON-RPC error).

## Running and registering

```bash
infernaut-mcp [--url URL] [--key KEY] [--profile client|server]
```

| Flag | Environment fallback | Default | Meaning |
|---|---|---|---|
| `--url` | `INFERNAUT_URL` | `http://127.0.0.1:4040` | Gateway base URL |
| `--key` | `INFERNAUT_MCP_KEY` | none | Bearer key sent on every call |
| `--profile` | — | `server` | `client` hides and refuses the server-profile tools |

The key is resolved per call, not at startup: a missing key fails tools with
an actionable message instead of crashing the harness at launch.

Register with an MCP-capable harness (Claude Code style):

```json
{
  "mcpServers": {
    "infernaut": {
      "command": "infernaut-mcp",
      "env": {
        "INFERNAUT_URL": "http://127.0.0.1:4040",
        "INFERNAUT_MCP_KEY": "…server key…"
      }
    }
  }
}
```

Inside the container the binary is at `/usr/local/bin/infernaut-mcp`, so
`docker exec -i infernaut_infernaut_1 infernaut-mcp --url http://127.0.0.1:4040 --key …`
works without any network exposure.

## Key profiles

Authorization is entirely the gateway's: the MCP server forwards one bearer
key and the gateway's existing gate decides.

- **Server key** (value of `server.api_key_env`): all 14 tools. Admin paths
  under `/infernaut/v1/*` are server-key-only at the HTTP layer, so this key
  is the permission boundary for mutations.
- **Named client key** (`[[clients]]`): pair with `--profile client`. The
  mutation and admin-observation tools are hidden from `tools/list` and
  refused at `tools/call`; the remaining tools (`health`, `models_list`) are
  the same reads the inference contract already allows.

Give harness users the smallest key that fits the job; the tool list follows
the key, not the other way round.

## Tools

| Tool | Profile | Destructive | Maps to |
|---|---|---|---|
| `health` | client+ | no | `GET /health` |
| `models_list` | client+ | no | `GET /v1/models` |
| `config_status` | server | no | `GET /infernaut/v1/config/status` |
| `config_get` | server | no | `GET /infernaut/v1/config` (raw TOML) |
| `config_validate` | server | no | `POST /infernaut/v1/config/validate` |
| `config_apply` | server | **yes** | `PUT /infernaut/v1/config` |
| `config_reload` | server | **yes** | `POST /infernaut/v1/config/reload` |
| `restart_request` | server | **yes** | `POST /infernaut/v1/restart` |
| `probes_list` | server | no | `GET /infernaut/v1/probes` |
| `probes_status` | server | no | `GET /infernaut/v1/probes/{job_id}` |
| `probes_run` | server | **yes** | `POST /infernaut/v1/probes` |
| `routing_explain` | server | no | `POST /infernaut/v1/routing/explain` |
| `metrics_summary` | server | no | `GET /infernaut/v1/metrics` |
| `events_tail` | server | no | `GET /infernaut/v1/events` (bounded SSE window) |

### The agent config loop

The intended sequence for a config change is two calls, neither of which can
half-execute:

1. `config_validate` with the complete new TOML. Runs the exact boot checks
   (`Config::parse_bytes` + `validate_environment_keys`, shared code with
   apply and boot) against the bytes with **zero** filesystem side effects,
   returning `{valid, summary}`.
2. `config_apply` with the same bytes. Validates again before any write,
   takes the editor lock, writes a timestamped backup sibling, replaces the
   live file atomically (`write_atomic`), then reloads through the supervisor.
   The response carries `applied`, `generation`, `needs_restart`, the
   section diff, the backup path, and `written_sha256` vs `config_sha256`
   (equal means file and applied config agree). If reload rejects the bytes,
   the previous file is restored and the response says so (`restored`,
   `live_sha256`) — the old generation never stopped serving.

`restart_request` refuses without a non-empty reason, refuses when
`needs_restart` is empty (hot changes are already live via reload; pass
`force: true` only for a real reason), and throttles repeats within the
uptime floor (`INFERNAUT_RESTART_UPTIME_FLOOR_SECS`, default 120). On accept
it responds first, then SIGTERMs the gateway; the supervisor/compose
restart policy relaunches it. `config_status` and `health` expose
`boot_id` + `uptime_seconds` so an agent can prove a restart actually
happened instead of guessing.

`routing_explain` answers "why did this prompt go to that model?": the live
routing decision (`selected_model`, ranked candidates, classification) for
any route and prompt, byte-identical to the `infernaut routing explain` CLI.

## Errors

Tool-originated failures are returned inside `tools/call` results with
`isError: true`, including the gateway's `api_error` envelope verbatim
(truncated at 2 KiB), so the model can self-correct. Only protocol misuse
gets JSON-RPC errors (`-32700` parse, `-32600` invalid request/batching,
`-32601` unknown method, `-32602` bad params).

## Limitations

- No `structuredContent`/`outputSchema`: tool results are text content only.
- `events_tail` reads a bounded SSE window (default 20 events, max 200)
  rather than a persistent subscription.
- One page of tools; no `listChanged` (tool set changes need a restart of
  the MCP server).
