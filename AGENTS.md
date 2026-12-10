# Agent operations contract

Rules for coding agents editing and redeploying an Infernaut configuration.
The gateway serves a shared lab; a bad restart takes it down for everyone.

## Prefer the MCP admin tools

- If the harness exposes the `infernaut` MCP server, use its tools instead of
  hand-rolled shell steps: `config_apply` (validate → atomic write → backup →
  live reload, one transaction), `config_status`/`health` (generation,
  `boot_id`, `uptime_seconds`), `restart_request` (reason required; refuses
  when nothing cold changed and inside the throttle window), probes/metrics/
  events reads, and `routing_explain` (route + prompt → the live decision, the
  RCA tool for misrouted requests). The rules below are what those tools
  enforce server-side.
- Without MCP, follow the shell contract below.

## Edit atomically

- Write the new TOML to a temporary sibling file, then rename it over
  `infernaut.toml`.
- Never use `cat > infernaut.toml`, a truncating redirect, or an in-place
  editor write: a reader can observe a half-written file.

## Validate before every restart

- Always run `infernaut config validate <path>` and require exit 0 before any
  restart. A nonzero exit means the new config will not boot.
- `validate` catches TOML syntax errors, unknown fields, broken pools (every
  member must exist as a known model), and invalid routing targets.
- Use `infernaut config doctor <path> --json` for actionable hints: provider
  reachability, credential presence, and model reconciliation findings.

## Reload instead of restart

- Config changes apply live. After editing atomically, trigger a reload:
  `POST /infernaut/v1/config/reload` with the server key, or
  `docker kill --signal=HUP <container>`.
- The gateway validates the file itself (same checks as boot). A rejected
  reload keeps serving the previous generation; `GET
  /infernaut/v1/config/status` and `config_error` on `/health` report why.
- Cold fields (`server.listen`, `server.api_key_env`, `server.model_id_format`,
  `server.model_order`, `server.catalog_refresh_seconds`, `plugins`) are
  listed under `needs_restart` in the response and only take effect at the
  next restart. Restart (fast, below) only for those or a new binary.
- Reload never kills in-flight requests; they finish on the generation they
  started with.

## Restart fast

- Fast restart: `docker restart -t 1 <container>`.
- Plain `docker restart` (and compose restart) honors a 16-minute graceful
  drain: it blocks until in-flight requests finish. Use it only when draining
  is actually wanted.
- systemd deployments behave similarly: a unit with a long `TimeoutStopSec`
  drains before stopping. Match the timeout to the intent.

## Never restart-loop

- On a boot failure, read `docker logs --tail 50` first. The error text names
  the broken field or path.
- Fix the config, validate, then restart again. Restarting the same broken
  config repeatedly only churns the lab.

## Last-known-good recovery

- A gateway that came up despite a broken live config logs loudly and reports
  a `config_error` field on `GET /health` naming the broken path. The lab
  keeps serving from the last-known-good config meanwhile.
- Recovery: fix the live config, `infernaut config validate <path>`, then
  fast-restart. Do not delete state or the state directory to "fix" this.

## Non-negotiables

1. `infernaut config validate <path>` exits 0 before every restart.
2. Config writes are atomic: temp file plus rename.
3. One restart at a time; never restart a second container while one drains.
4. Read the error text before editing again while a failure is ongoing.

More configuration detail: [docs/CONFIGURATION.md](docs/CONFIGURATION.md).
