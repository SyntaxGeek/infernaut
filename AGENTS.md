# Agent operations contract

Rules for coding agents editing and redeploying an Infernaut configuration.
The gateway serves a shared lab; a bad restart takes it down for everyone.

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
