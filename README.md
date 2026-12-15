# Birdsong

See what coding agents have been doing in a local checkout. Birdsong collects
activity from Codex, Claude Code and [other coding harnesses](docs/report.md),
shows a live terminal roster and lets agents query the same observations as JSON.

```text
Birdsong  /  Roster    sessions 2    shared files 1

forest  62cd25f4
  • Codex   8195a4d5          working                  4s ago
      shared  src/lib.rs  (4s ago)
  ! Claude  2fe14512          permission requested     1s ago
      shared  src/lib.rs  (3s ago)
```

## Try it

On macOS or Linux with Rust 1.89 or newer, run the demo from this checkout.

```sh
./scripts/demo.sh
```

The demo starts a temporary collector, sends sample events through both hook
adapters, prints the roster and a JSON conflict query, then cleans up.
It requires no agent account or plugin installation.

## Use it locally

Install the CLI and run the collector and live roster in one terminal.

```sh
cargo install --locked --path crates/birdsong
birdsong serve --watch
```

Press Ctrl+C to stop both. To keep collecting when you close the roster,
run `birdsong serve` separately and connect with `birdsong watch`.
If a collector is already running, use `birdsong watch` to attach to it.

## Connect agents

From the Birdsong checkout, choose one host or use `--all` for every supported
CLI on PATH. Keep the checkout available as the local marketplace source.

```sh
birdsong install codex
birdsong install claude
# Or install both in one step
birdsong install --all

birdsong plugins list
birdsong doctor
```

Start a new session. In [Codex](https://learn.chatgpt.com/docs/hooks),
review and trust the Birdsong hooks in `/hooks`. In
[Claude Code](https://code.claude.com/docs/en/hooks), check `/hooks`.
Make sure `birdsong` is on the PATH inherited by each agent.

**Filenames are opt-in.** Set `BIRDSONG_FILES=1` in the environment that
starts an agent to include checkout-relative paths for supported edits.
Shell commands are never parsed to infer edits.

Both packages include a `roster` skill. Hooks report observations automatically
and return a neutral result even if the CLI or collector is absent. A plugin can
report activity in any workspace where the host enables it. Disable the plugin
in the host to stop reporting.

To verify delivery, take a turn in the agent and run `birdsong who --repo .`
in the same checkout. The roster shows recent observations. A quiet agent
can disappear after five minutes, and a shared edit never grants a lock.

## Check a workspace

```sh
birdsong who --repo .
birdsong attention --repo .
birdsong conflicts --repo .
birdsong status --json
birdsong subscribe --repo . --events attention,conflicts --json
```

Use `watch` for a live roster or `subscribe` for a stream of changes.
A subscription starts with the current state, then reports matching
transitions as they happen. [See the event format](docs/cli.md#subscribe-to-changes).

The collector keeps observations in memory. Prompts, transcripts, command
bodies and tool output stay out of the roster. Other processes running as
your user can read and publish activity.

- [CLI reference](docs/cli.md) covers filters, JSON, limits and troubleshooting.
- [Connect another harness](docs/report.md) with `birdsong report`.
- [Upgrading](crates/birdsong/CHANGELOG.md) covers collector and plugin changes.

## Development

- [Rust workspace](crates/birdsong) contains one CLI binary. `event` adapts host
  JSON, `collector` owns state, `ipc` handles the local socket and `view`
  produces terminal and machine-readable results. The `plugins` module
  delegates installation and inspection to the two host CLIs.
- [Codex](plugins/codex/birdsong) and [Claude Code](plugins/claude/birdsong)
  packages carry host-specific manifests, hooks and the roster skill.
- [Changelog](crates/birdsong/CHANGELOG.md) tracks user-facing changes.
  [Contributing](CONTRIBUTING.md) lists the local checks.

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
