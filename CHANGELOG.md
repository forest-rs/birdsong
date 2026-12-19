<!-- Instructions

This changelog follows the patterns described here: <https://keepachangelog.com/en/>.

Subheadings to categorize changes are `added, changed, deprecated, removed, fixed, security`.

-->

# Changelog

The latest release notes for Birdsong are for [0.1.0](#010-2026-12-15).

## [Unreleased]

### Added

- Show current and recently completed tool categories in the roster without
  sharing tool names, arguments or commands.
- Observe Cargo build locks (`target/debug` and `target/release`) and Git index locks
  (`<git-dir>/index.lock`) via non-blocking local probes with `birdsong locks`,
  `birdsong observe`, `birdsong serve --observe DIR`, `subscribe --events locks`
  and opportunistic hook checks. The roster highlights possible
  contention when lock observations coincide with tool activity.
- Link sibling Git worktrees via a hashed `repo_id` so unscoped `conflicts` and
  `who` queries highlight cross-worktree file overlaps (`worktree_overlaps`).
- Publish short-lived `PreToolUse` edit intents (`pending_edits`) when file
  sharing is enabled and retract them atomically on completion.
- Preserve `phase_age_ms` and lock `held_ms` across same-phase refreshes and
  lease heartbeats using independent `ruthere` observation origins.
- Install the Antigravity plugin to report sessions, tool activity and failures.
  Subagents share the parent session handle when available.
- Connect paired machines with WebTransport and optional mDNS discovery.
  Windows can run the network client. Unix sockets remain the default.
  A valid collector certificate and its pin survive restarts.
- Recover live LAN rosters and subscriptions after brief interruptions.
  Consumers should replace their state on every baseline.

### Changed

- Build release archives with LAN support, including an x86-64 Windows client.
  Network listening and discovery remain opt-in.
- Replicate watches with `ruthere_wire` on both transports. Upgrade clients
  together and restart the collector for the new `birdsong_version` field.
  Repeated reports advance the sequence while unchanged attention and
  conflict alerts stay quiet.
- Keep permission requests visible for an hour by default. Configure the
  window with `serve --approval-secs`. Ordinary activity and edits keep
  their existing timeouts.

## [0.1.0][] (2026-12-15)

Initial release.

[Unreleased]: https://github.com/forest-rs/birdsong/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/forest-rs/birdsong/releases/tag/v0.1.0
