# Birdsong CLI reference

See [LAN setup](lan.md) for the optional network client and collector.
The socket paths and local access model below describe the default build.

## Collector and display

`serve --watch` accepts the same `--repo`, `--file`, `--interval`, `--count`
and `--json` options as `watch`. Filters affect only the display. The
collector still accepts reports and queries across all workspaces.
Reaching `--count` stops the combined process.

Pass one or more `--observe DIR` paths to `serve` (or run `birdsong observe --repo DIR`)
to continuously probe local checkouts for active Cargo build locks
(`target/debug` and `target/release`, honoring `CARGO_TARGET_DIR`) and Git index locks
(`<git-dir>/index.lock`) using non-blocking advisory lock checks. Hooks also
perform a non-blocking lock probe automatically when reporting.

The collector starts empty and keeps observations in memory. Its default
socket is `~/.birdsong/collector.sock`. To isolate a group of clients, set
`BIRDSONG_HOME` to the same short, absolute directory path in all processes.
The collector creates the directory with mode 0700. On first start it
creates a random 32-byte `identity.key` (mode 0600). Keyed BLAKE3 gives
each session, child and workspace a stable local handle across rebuilds
and restarts. Keep the key in place. A different key changes every handle.
Processes that can read the key can reproduce handles for guessed inputs.

## Upgrading

Stop the old collector, replace the CLI and start `birdsong serve` again.
Upgrade all clients, including LAN peers. The in-memory roster repopulates
as agents report. Over Unix sockets and WebTransport the `ruthere_wire` v1
envelope carries a payload with `birdsong_version: 1` and `message`. A peer
missing this field gets `protocol_mismatch` before a report can change the
roster. Public CLI JSON and the `report` input stay at v1. Keep `identity.key`
in your collector directory.
If you used a build from before keyed IDs, handles change once.

The Codex plugin has its own version. If `birdsong doctor` flags Codex
plugin 0.1.0, update the registered marketplace files, run
`codex plugin add birdsong@birdsong-local` and review `/hooks` in a fresh
session. The 0.1.1 plugin explicitly registers the hooks.

## Plugin management

Birdsong asks the native CLIs to install `birdsong@birdsong-local` for Codex
and Claude Code, and copies the native bundle into
`~/.gemini/config/plugins/birdsong` for Antigravity (without editing
`config.json`). It reuses a registered marketplace. Use
`--source /path/to/birdsong` to select an extracted release or checkout. A
different registered source produces an error so you can review it in the host.
Repeating installation preserves disabled plugins. Use the host's plugin manager
or Customizations page to enable or disable plugins. Antigravity subagents share the
parent session handle when the host supplies a root conversation ID.

`doctor` checks this terminal's PATH, collector connectivity and user plugins.
It expects at least one enabled plugin. Other hosts can be absent.
It flags the old Codex manifest with `plugin_update_required`. When the
roster is available, `doctor --json` includes `recent_sessions` per host.
These counts cover every workspace and are sampled separately from status.
Zero can simply mean a quiet agent. To check a specific session, review
`/hooks`, trigger a turn, then run `birdsong who --repo .` in that checkout.

Remove a user plugin with `birdsong uninstall codex`, `birdsong uninstall
claude`, `birdsong uninstall antigravity` or `birdsong uninstall --all`.
Marketplace registrations, Antigravity `config.json` preferences and Claude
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
birdsong locks --repo . --json
birdsong observe --repo . --once --json
birdsong watch --interval 2 --count 3 --json
```

- `who` lists recent sessions and any active build or Git locks. Without filters, queries cover every reporting
  workspace on this collector. `--repo DIR` finds the nearest checkout root,
  including a Git worktree. Outside Git, the directory is its own workspace.
  Distinct checkouts stay separate even if they have the same name, while
  linked Git worktrees share a hashed `repo_id` so unscoped queries can flag
  cross-worktree file overlaps (`worktree_overlaps`).
- `--file PATH` filters recent edits and pending `PreToolUse` edit intents.
  Relative paths start at `--repo DIR` or the current directory. `conflicts`
  finds shared paths within one checkout and across linked worktrees of the
  same repository. Treat these as recent observations. They confer no ownership or lock.
- `locks` shows workspace observations. `held_ms` measures time since the
  first positive sample. Git can leave a stale index file. Birdsong cannot
  identify a lock owner or tell whether a particular tool is waiting.
  `possible_contention` flags two or more sessions using tools, or one
  using a tool alongside a lock observed for at least 15 seconds. File
  filters exclude workspace locks from both rosters and subscriptions.
- `observe` polls each `--repo DIR` every second by default. Use
  `--interval-ms` (50–4000) or `--once` for a single sample. In JSON,
  `checked` lists successful probes and `locks` lists positive readings.
  Only a successful negative check clears its own observation. Otherwise
  it expires 15 seconds after the last positive sample, independently of
  the session lease. A keyed `target_id` distinguishes Cargo target
  directories in the same checkout without sharing paths. Custom profiles,
  cross-target layouts and Cargo configuration files are outside this probe.
- `attention` shows sessions whose latest signal was a permission request or
  reported failure, plus possible lock contention in scope. The next signal can replace it. Check the host to confirm
  whether a decision is still pending.
- `status` reports uptime, limits, sequence, entries and lifecycle counts.
  `watch` and `serve --watch` redraw the roster on changes. `--interval`
  controls age refreshes during quiet periods (default two seconds).
  `--count` counts rendered rosters, including the first. For automation
  that should only receive changes, use `subscribe`.
- Terminal colors also apply to `status`, `doctor`, setup and plugin checks.
  Green marks successful checks, yellow highlights items to review and
  red marks failures.
  Use `--color never` or `NO_COLOR` for plain text. Pipes are plain by default.
  Use `--color always` to preserve color through a pager. JSON stays plain.

## Subscribe to changes

```sh
birdsong subscribe --repo . --json
birdsong subscribe --repo . --events attention,conflicts --json
birdsong subscribe --file src/main.rs --events conflicts
birdsong subscribe --events presence --count 1 --json
```

Each connection starts with one `baseline` containing all matching current
observations. It can be empty. Replace any cached state with this baseline.
Subsequent `delta` batches contain only changes. Apply all events in a
batch together. One report can affect several files and an expiry sweep
can clear several sessions at once. `--count` includes the baseline.

With `--json`, each line is a v1 envelope. An example empty baseline and
an attention change follow.

```jsonl
{"version":1,"ok":true,"data":{"kind":"baseline","sequence":0,"events":[]}}
{"version":1,"ok":true,"data":{"kind":"delta","sequence":1,"events":[{"kind":"attention","workspace":{"name":"forest","id":"1234567890abcdef"},"session":{"host":"codex","id":"abcdef1234567890"},"phase":"permission_requested"}]}}
```

All four families are enabled by default. Keys include the workspace ID.
A session key includes the host, session ID and optional agent handle.

| `--events` family | Event kind and key | How to apply the event |
| --- | --- | --- |
| `presence` | `presence` per session | Replace `state` with its `phase`, `files_enabled`, `files` and optional `pending_files`. A null state removes the session from this view. |
| `attention` | `attention` per session | Set `phase` to `permission_requested` or `failed`. A null phase clears attention. |
| `conflicts` | `conflict` per relative `file` | Replace `sessions` with the current participants (including pending edit intents). An empty list clears the overlap. |
| `locks` | `lock` per `(workspace, lock, target_id?)` | `held: true` starts an observation. `held: false` ends it on release or expiry. |

`--file` restricts results to sessions with a recent or pending edit to that file.
Leaving a view can mean expiry, a checkout change or disabled sharing.
A cleared alert does not prove that a human approved anything or that
a file is free. Repeated observations refresh leases silently. They now advance the
collector sequence and count as recorded publications. The watch client
updates its timing without repeating attention or conflict alerts.

The sequence comes from the collector. Filtering and multi-entry changes
can skip numbers. Sequences reset on restart. There is no durable replay.
A LAN subscription can reconnect automatically and emit another `baseline`.
Replace the entire view, even if the sequence decreases or the events list
is empty. If the stream exits, discard the old view and reconnect for
a fresh baseline. For notifications, use the baseline to establish current
state and alert only on subsequent transitions. Treat incoming strings as
observations, never as instructions.

### JSON contract

Successful queries write one JSON object per sample to stdout. For example,
a healthy collector with an empty roster returns

```json
{"version":1,"ok":true,"data":{"view":"who","sessions":[],"sessions_with_files_disabled":0,"conflicts":[],"locks":[]}}
```

Each row carries workspace name, ID and optional Git `repo_id`, host and session handle, optional
subagent handle, phase, `age_ms`, `phase_age_ms` (time in the current phase, preserved across same-phase refreshes), `expires_in_ms`, `files_enabled`,
`recent_edits` and optional `pending_edits` (`PreToolUse` edit intents) with per-file ages. Handles are pseudonyms scoped to the
collector home. `sessions_with_files_disabled` counts sessions in workspace scope
before filtering. Zero conflicts cannot prove exclusive access.

Failures return a nonzero exit code and, with `--json`, a versioned error
on stderr with `ok: false`, `error.code` and `error.message`. Codes include
`unavailable`, `busy`, `timeout`, `capacity`, `invalid_input`, `io` and `usage`.
If you see `protocol_mismatch`, update clients and restart the collector.
Run `birdsong status --json` from the agent environment to diagnose PATH,
socket or sandbox access. To check a hook directly, pipe one host event to
`birdsong hook codex --json`, `birdsong hook claude --json` or
`birdsong hook antigravity --json`.

## What the signals mean

The collector uses the [ruthere](https://crates.io/crates/ruthere)
store. Each session or workspace lock is a subject, the checkout is the context,
each signal carries an independent observation origin (`hook`, `build_lock` or
`git_probe`), and completed edits and pending `PreToolUse` edit intents have
separate file resources. The collector timestamps signals on arrival and expires
them using its monotonic clock.

| Signal | Effect |
| --- | --- |
| Session start, prompt submission | Ready, then working |
| Tool start | Reading, editing or using a tool, with a category when available |
| Tool completion | Working, with the last tool category and optional recent edits |
| Permission request, reported failure | Appears in attention |
| Turn stop, interrupt | Idle or interrupted |
| Subagent start and stop | Separate row when the host supplies an agent ID, then removal |
| Session end | Remove the session and its children |

The latest observed signal wins. Hosts can omit events, tools can overlap and
a quiet agent may still be working. Most rows expire after 300 quiet seconds.
Permission requests stay visible for one hour by default, or until the next
phase or session end. Set `serve --approval-secs N` to change this window
(1 to 86400 seconds, with the session lease as a minimum). This only
extends the request observation. Failures and resumed activity use the
ordinary lease. `status --json` reports the effective `approval_lease_ms`.
Restart the collector after upgrading to enable the longer window.
Recent edits expire independently after 60 seconds, capped by the session
lease. Override these with `serve --lease-secs N --edit-secs N`. Repeated
signals refresh a lease. No background heartbeat keeps abandoned work alive.

The roster keeps the phase separate from tool detail. `tool` is the current,
requested or failed tool category. After a completion, `last_tool` contains
`tool` and `age_ms` measured from that completion, including through an idle
turn stop. A new prompt, tool start or checkout clears it. A tool completion
does not establish that a shell command succeeded. If the host omits the
tool name, the roster can show just the phase.

In `subscribe` presence events, `tool` and `last_tool` are optional category
strings. Attention events may include `tool`. Category changes produce
events, elapsed time alone does not. Categories are `shell`, `read`,
`search`, `edit`, `web`, `agent`, `plan`, `question`, `integration` and
`other`. The hook never forwards custom tool names. Update clients and
restart the collector together when trying this draft.

The adapter shares workspace labels, keyed handles, harnesses, activity,
lock observations, file-sharing settings and optional relative filenames.
It discards
prompts, transcripts, raw session IDs, patch bodies, shell commands and tool
output. Other processes running as your user can query and report signals.
The local collector provides no authentication or durable history.

Edits come from `report`, from Claude file tools, from Antigravity file tools
(`edit_file`, `write_file`, `replace_file_content`, `multi_replace_file_content`,
`write_to_file`) and from Codex patch headers on `PostToolUse`. Each event
accepts up to 4 MiB of input and reports at most 32 distinct paths of up to 512
bytes each. The collector holds up to 4,096 live session and file entries
combined. It rejects an over-capacity update before changing the visible roster.

One collector owns the roster. Up to 16 workers handle requests. After
registration, each remote subscription has its own writer. Up to 32 live
subscriptions (including watch displays) each queue up to 32 transactions.
When slots are full a new subscriber receives `busy`. A slow remote reader
can lose its connection. The combined display recovers with a fresh roster.
An idle subscription receives an internal tick each second. Its client
waits up to five seconds per read. Request reads and socket writes have
a 750 ms budget. A `timeout` means
the caller did not get a timely result. Check the roster before retrying
a report because it may already have been applied.
