# Changelog

All notable changes to this project will be documented in this file. The
format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
the project intends to use [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.3.0] - 2026-12-16

### Added

- Pool-targeting aliases: exact model aliases can target configured pools in
  catalog resolution and the configurator picker. Alias context contracts are
  enforced during pool member selection, pool target capabilities are published,
  and recipe slot pickers list configured pools. Pool in-flight slots are
  reserved atomically.

### Changed

- README: complete the API surface table with the admin endpoints (config
  get/put/validate/reload/status, routing explain, probes list, restart,
  events) plus an auth note; add Documentation index rows for the MCP admin
  server and the release checklist.

## [0.2.0] - 2026-12-12


### Dependencies

- Upgrade Ratatui to 0.30.2 and Crossterm to 0.29; use patched LRU 0.18.4
  and remove unmaintained paste.
- Replace yanked chacha20 0.10.1 with 0.10.2 in the dependency lockfile.

### Added

- Unified OpenAI- and Anthropic-compatible model gateway.
- Local and cloud provider discovery with explicit privacy realms.
- Live configuration reload: apply edits with
  `POST /infernaut/v1/config/reload` (server key) or SIGHUP. Reload validates
  with the boot checks, swaps atomically, keeps in-flight requests on their
  generation, refuses broken files while serving the previous generation,
  refreshes the last-known-good snapshot on success, and reports cold fields
  that still need a restart.
- MCP admin server `infernaut-mcp`: stdio Model Context Protocol tools for
  gateway operations — `config_apply` (validate before write, atomic write,
  timestamped backup, live reload, `needs_restart` in one transaction),
  `config_validate` (dry-run the boot checks and report a summary, never
  touching disk), `routing_explain` (the live routing decision for a route and
  prompt — the RCA tool), config get/status/reload, probes list/status/run,
  models, metrics, events, and a reason-required, churn-guarded
  `restart_request`. Server side: `PUT`/`GET /infernaut/v1/config`,
  `POST /infernaut/v1/config/validate`, `POST /infernaut/v1/routing/explain`,
  `GET /infernaut/v1/probes`, `POST /infernaut/v1/restart`, plus `boot_id` and
  `uptime_seconds` on `/health` and config status. The restart uptime floor is
  overridable via `INFERNAUT_RESTART_UPTIME_FLOOR_SECS`. Hand-rolled MCP
  2025-06-18 subset, no new dependencies; `--profile client` exposes read-only
  tools for client keys.
- Deterministic physical IDs, virtual routes, exact aliases, and harness
  recipes.
- Model pools: operator-declared interchangeable members behind one `pool/`
  name with conversation affinity, least-loaded, or round-robin selection,
  in-flight caps, realm and context contracts, and fail-closed
  `pool_no_eligible_member` behavior; aliases and recipe slots may target
  pools. The configurator's Pools screen manages members, realms, selection,
  TTL, in-flight caps, and context contracts.
- Last-known-good configuration boot: the gateway snapshots each loaded
  configuration to the state directory and, when the live file is broken,
  serves the snapshot instead of boot-looping, logging the failure and
  exposing it via a `config_error` field on `/health`.
- Agent operations contract (`AGENTS.md`): validate with
  `infernaut config validate` before every restart, write configuration
  atomically, and use a fast 1-second restart.
- Adaptive routing, context contracts, compression dispatch, and tool-loop
  pinning.
- Guided configuration TUI and read-only Infernaut Mission Control observer.
- Dedicated OpenAI-compatible transcription and speech synthesis lanes.
- Optional observer plugins and report-only keyword/regex sniffer.
- Structural prompt-injection scanner `infernaut-sentinel`: parses request
  bodies into provenance-tagged segments and applies injection-marker,
  Unicode-smuggling, homoglyph, encoded-payload, and hidden-markup detectors
  to untrusted tool-result content, with sniffer-style JSONL findings and
  evidence. Segments are deduplicated by hash, so clients that resend the full
  transcript on every call produce one finding per distinct segment, and all
  findings plus evidence are bounded by a configured disk quota.
- Content-free runtime metrics and provider-error diagnostics.

### Changed

- Restructured the README for public launch: grouped feature overview with
  screenshots of Mission Control and the configurator, and moved model-catalog
  and Hermes audio deep-dives into new `docs/MODEL_CATALOG.md` and
  `docs/HERMES_AUDIO.md` pages. No behavior changed.
- Replaced lab-internal hostnames in test fixtures and recipe examples with
  fictional provider names.
- Marked the xAI adapters as not yet verified against the live xAI API in the
  README.

### Security

- Reject upstream redirects and bound request, buffered-response, and SSE buffers.
- Serialize OAuth store updates and refuse stale configuration-editor saves.
- Isolate routing pins by client, with optional session IDs and bounded caches.
- Fail closed on failed, incomplete, or truncated Codex event streams.

### Deployment

- Rust 1.89 minimum, Docker/Compose packaging, and container TUI instructions.
- Graceful SIGINT/SIGTERM draining and bounded provider-header/OAuth-refresh waits.
- Server and observer use the executable's non-shell dotenv loader.
- Codex reasoning effort is preserved; unsupported output caps are explicitly warned.

### Security (existing)

- Fail-closed privacy locks, realm constraints, route resolution, and client
  authentication.
- Local credentials, operator configuration, backups, and plugin evidence are
  excluded from version control and distribution packages.

[Unreleased]: https://github.com/SyntaxGeek/infernaut/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/SyntaxGeek/infernaut/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/SyntaxGeek/infernaut/compare/623722b...v0.2.0
