<!-- Instructions

This changelog follows the patterns described here: <https://keepachangelog.com/en/>.

Subheadings to categorize changes are `added, changed, deprecated, removed, fixed, security`.

-->

# Changelog

## Unreleased

### Added

- Subscribe to live presence, attention and file overlaps with
  `birdsong subscribe`. Each connection starts with a baseline. Use
  `--json` for [machine-readable changes](../../docs/cli.md#subscribe-to-changes).
- Collect local Codex and Claude Code activity in memory using `ruthere`.
- Inspect recent sessions, permission requests, failures and overlapping
  edits in the terminal or with versioned JSON queries.
- Run the foreground collector and install the two local plugins independently.
- Install, inspect and remove user plugins through the native Codex and
  Claude Code marketplaces. Check PATH, collector and plugin state with
  `birdsong doctor`.
- Publish presence from independent adapters with `birdsong report <host>`
  and v1 JSON. Consumers should accept additional strings in `session.host`.
  Restart the collector after upgrading before using new host names.
- Run the collector and live roster in one terminal with `birdsong serve --watch`.
  The standalone `serve` and `watch` commands remain available.
- Color roster hosts, phases and shared files. Control terminal colors
  with `--color auto|always|never` or `NO_COLOR`.

### Changed

- Restart the collector after updating to enable subscriptions and streaming
  watches. Earlier collectors still serve one-shot queries. Both watch
  modes now redraw on changes. `--interval` controls quiet age refreshes, so
  `--count` may complete sooner than with fixed-interval polling.
- Use typed error codes. A stopped collector now reports `unavailable` in
  combined watch mode too. The `listener` code remains for listener failures.
  A newer peer's unrecognized code maps to `unknown` with its message intact.
- Extend terminal colors to status, doctor, setup, plugin checks and errors.
  Doctor flags the old Codex plugin and shows recent sessions separately
  from installation state. Its JSON adds optional per-host `recent_sessions`.
- Use per-home keyed BLAKE3 session, child and workspace handles. Existing
  handles change once. Keep `identity.key` in the private collector directory
  to preserve handles across restarts and Rust toolchain upgrades.
- Version local socket requests and replies separately from report JSON.
  Restart the collector after upgrading. Old and new peers now report
  `protocol_mismatch` instead of applying incompatible messages.

### Fixed

- Declare the Codex hook file explicitly. Refresh the 0.1.0 plugin with
  `codex plugin add birdsong@birdsong-local` and review `/hooks` in a new session.
- Scope Codex plugin checks to `birdsong-local`, show progress during setup
  and time out stalled host commands so other hosts can still run.
- Keep the collector responsive during slow socket reads and writes.
  Deadline failures now return `timeout` instead of a platform-specific `io` error.
