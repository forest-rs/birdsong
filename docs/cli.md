# Birdsong CLI reference

## Collector and display

`serve --watch` accepts the same `--repo`, `--file`, `--interval`, `--count`
and `--json` options as `watch`. Filters affect only the display. The
collector still accepts reports and queries across all workspaces.
Reaching `--count` stops the combined process.

The collector starts empty and keeps observations in memory. Its default
socket is `~/.birdsong/collector.sock`. To isolate a group of clients, set
`BIRDSONG_HOME` to the same short, absolute directory path in all processes.
The collector creates the directory with mode 0700. On first start it
creates a random 32-byte `identity.key` (mode 0600). Keyed BLAKE3 gives
each session, child and workspace a stable local handle across rebuilds
and restarts. Keep the key in place. A different key changes every handle.
Processes that can read the key can reproduce handles for guessed inputs.

## Plugin management

Birdsong asks the native CLIs to install `birdsong@birdsong-local`. It
reuses a registered marketplace. To select a checkout from elsewhere, pass
`--source /path/to/birdsong`. A different registered source produces an
error so you can review it in the host. Repeating installation preserves
disabled plugins. Use the host's plugin manager for updates.

`doctor` checks this terminal's PATH, collector connectivity and user plugins.
It expects at least one enabled plugin. A missing second host is fine.
It flags the old Codex manifest with `plugin_update_required`. When the
roster is available, `doctor --json` includes `recent_sessions` per host.
These counts cover every workspace and are sampled separately from status.
Zero can simply mean a quiet agent. To check a specific session, review
`/hooks`, trigger a turn, then run `birdsong who --repo .` in that checkout.

Remove a user plugin with `birdsong uninstall codex`, `birdsong uninstall
claude` or `birdsong uninstall --all`. Marketplace registrations and Claude
project installations stay in place. With `--all`, both operations skip
missing hosts and fail if none are found or any available host fails.
Successful changes on other hosts are kept.

Birdsong shows progress on stderr and checks only the `birdsong-local`
marketplace when listing Codex plugins. Each host command has a timeout of
20 seconds for checks or 120 seconds for changes. If one times out, check
`birdsong plugins list` before retrying. All commands accept `--json`,
which suppresses progress and emits one result for plugin operations.
Look under `data.plugins` on success or `error.details.plugins` for partial
results.

## Query from a terminal or an agent

```sh
birdsong status --json
birdsong who --repo . --json
birdsong who --file src/lib.rs --json
birdsong attention --repo .
birdsong conflicts --repo . --json
birdsong watch --interval 2 --count 3 --json
```

- `who` lists recent sessions. Without filters, queries cover every reporting
  workspace on this collector. `--repo DIR` finds the nearest checkout root,
  including a Git worktree. Outside Git, the directory is its own workspace.
  Distinct checkouts stay separate even if they have the same name.
- `--file PATH` filters recent edits. Relative paths start at `--repo DIR` or
  the current directory. `conflicts` finds shared paths within one checkout.
  Treat these as recent observations. They confer no ownership or lock.
- `attention` shows sessions whose latest signal was a permission request or
  reported failure. The next signal can replace it. Check the host to confirm
  whether a decision is still pending.
- `status` reports uptime, limits, sequence, entries and lifecycle counts.
  `watch` samples a fresh roster every two seconds by default. It can miss
  events between samples.
- Terminal colors also apply to `status`, `doctor`, setup and plugin checks.
  Green marks successful checks, yellow highlights items to review and
  red marks failures.
  Use `--color never` or `NO_COLOR` for plain text. Pipes are plain by default.
  Use `--color always` to preserve color through a pager. JSON stays plain.

### JSON contract

Successful queries write one JSON object per sample to stdout. For example,
a healthy collector with an empty roster returns

```json
{"version":1,"ok":true,"data":{"view":"who","sessions":[],"sessions_with_files_disabled":0,"conflicts":[]}}
```

Each row carries workspace name and ID, host and session handle, optional
subagent handle, phase, `age_ms`, `expires_in_ms`, `files_enabled` and
`recent_edits` with per-file ages. Handles are pseudonyms scoped to the
collector home. `sessions_with_files_disabled` counts sessions in workspace scope
before filtering. Zero conflicts cannot prove exclusive access.

Failures return a nonzero exit code and, with `--json`, a versioned error
on stderr with `ok: false`, `error.code` and `error.message`. Codes include
`unavailable`, `busy`, `timeout`, `capacity`, `invalid_input`, `io` and `usage`.
If you see `protocol_mismatch`, update clients and restart the collector.
Run `birdsong status --json` from the agent environment to diagnose PATH,
socket or sandbox access. To check a hook directly, pipe one host event to
`birdsong hook codex --json` or `birdsong hook claude --json`.

## What the signals mean

The collector uses the published [ruthere](https://crates.io/crates/ruthere)
store. A session is the subject, the checkout is the context, the host is
the origin and recent edits have separate file resources. The collector
timestamps signals on arrival and expires them using its monotonic clock.

| Signal | Effect |
| --- | --- |
| Session start, prompt submission | Ready, then working |
| Tool start | Reading, editing or using a tool |
| Tool completion | Working, with optional recent edits |
| Permission request, reported failure | Appears in attention |
| Turn stop, interrupt | Idle or interrupted |
| Subagent start and stop | Separate row when the host supplies an agent ID, then removal |
| Session end | Remove the session and its children |

The latest observed signal wins. Hosts can omit events, tools can overlap and
a quiet agent may still be working. Silence expires a row after 300 seconds.
Recent edits expire independently after 60 seconds, capped by the session
lease. Override these with `serve --lease-secs N --edit-secs N`. Repeated
signals refresh a lease. No background heartbeat keeps abandoned work alive.

Only harness names, workspace labels, local handles, phase, file-sharing settings and
optional relative filenames cross the local socket. The adapter discards
prompts, transcripts, raw session IDs, patch bodies, shell commands and tool
output. Other processes running as your user can query and report signals.
The local collector provides no authentication or durable history.

Edits come from `report` or from Claude file tools and Codex patch headers
on `PostToolUse`. Each event accepts up to 4 MiB of input and reports at most
32 distinct paths of up to 512 bytes each. The collector holds up to 4,096
live session and file entries combined. It rejects an over-capacity update
before changing the visible roster.

Up to 16 workers handle socket reads and writes while one collector owns
the roster. A socket read or write has a 750 ms budget. A `timeout` means
the caller did not get a timely result. Check the roster before retrying
a report because it may already have been applied.
