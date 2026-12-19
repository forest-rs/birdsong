# Birdsong

See which coding agents need attention and where their edits overlap. Birdsong collects
activity from Codex, Claude Code, Antigravity and [other coding harnesses](docs/report.md),
shows a live terminal roster and lets agents query the same observations as JSON.

```text
Birdsong  /  Roster    sessions 2    shared files 1

forest  62cd25f4
  • Codex   8195a4d5          working                  4s ago
      shared  src/lib.rs  (4s ago)
  ! Claude  2fe14512          permission requested     1s ago
      shared  src/lib.rs  (3s ago)
```

**Using multiple machines?** Build this checkout with `--features lan`
to [connect trusted devices](docs/lan.md) over WebTransport. A Mac or Linux
machine can host the roster. Windows can join as a client. Discovery via
mDNS is optional. Released 0.1.0 builds are local only and include Codex
and Claude Code support. For Antigravity, use this checkout.

## Install on macOS or Linux

### With Cargo

With Rust 1.89 or newer, run `cargo install birdsong --locked`. Cargo
installs the CLI. For the released Codex and Claude Code plugins, extract the
[plugin source archive](https://github.com/forest-rs/birdsong/archive/refs/tags/v0.1.0.tar.gz)
to a permanent location and use that directory for `--source` below.

### With a prebuilt binary

Download the [release archive](https://github.com/forest-rs/birdsong/releases/latest)
for your machine. Choose `aarch64` for Apple silicon or ARM64 Linux and
`x86_64` for Intel Macs or x86-64 Linux. Linux builds use glibc.

From your download directory, replace `ARCHIVE.tar.gz` with the filename.

```sh
root="$HOME/.local/share/birdsong"
mkdir -p "$root" "$HOME/.local/bin"
tar -xzf ARCHIVE.tar.gz -C "$root" --strip-components=1
ln -s "$root/bin/birdsong" "$HOME/.local/bin/birdsong"
```

Put `~/.local/bin` on PATH for your shell and agents. Keep the extracted
directory in place. It contains the binary and the host plugin packages.

## Try it

```sh
birdsong serve --watch
```

Press Ctrl+C to stop both. To keep collecting when you close the roster,
run `birdsong serve` separately and connect with `birdsong watch`.
If a collector is already running, use `birdsong watch` to attach to it.

## Connect agents

Use the extracted directory as the local source. Pass its path to
`--source`. To install just one plugin, replace `--all` with `codex`, `claude`
or `antigravity`.

```sh
birdsong install --all --source "$HOME/.local/share/birdsong"
birdsong plugins list
birdsong doctor
```

Start a new session. In [Codex](https://learn.chatgpt.com/docs/hooks),
review and trust the Birdsong hooks in `/hooks`. In
[Claude Code](https://code.claude.com/docs/en/hooks), check `/hooks`.
In Antigravity, the installed plugin in `~/.gemini/config/plugins/birdsong`
can be reviewed in Customizations.
Make sure `birdsong` is on the PATH inherited by each agent.

The roster shows activity such as running a shell command, searching files,
or waiting for permission. After a tool finishes, its category and age stay
visible while the agent works or goes idle. No command text is shared.

**Filenames are opt-in.** Set `BIRDSONG_FILES=1` in the environment that
starts an agent to include checkout-relative paths for supported edits.
Shell commands are never parsed to infer edits.

All plugin packages include a `roster` skill. Hooks report observations automatically
and return a neutral result even if the CLI or collector is absent. A plugin can
report activity in any workspace where the host enables it. Disable the plugin
in the host to stop reporting.

To verify delivery, take a turn in the agent and run `birdsong who --repo .`
in the same checkout. The roster shows recent observations. Most quiet sessions
expire after five minutes. Permission requests stay visible for up to an
hour by default. Check the host to see if approval is still pending. A
shared edit never grants a lock.

## Check a workspace

```sh
birdsong who --repo .
birdsong attention --repo .
birdsong conflicts --repo .
birdsong locks --repo .
birdsong status --json
birdsong subscribe --repo . --events attention,conflicts,locks --json
```

To continuously watch Cargo build locks (`target/debug` and `target/release`) and Git index
locks (`index.lock`) without extra hooks, pass `--observe DIR` to `serve`
(for example `birdsong serve --watch --observe .`) or run `birdsong observe --repo .`.

Use `watch` for a live roster or `subscribe` for a stream of changes.
A subscription starts with the current state, then reports matching
transitions as they happen. [See the event format](docs/cli.md#subscribe-to-changes).

## Put presence in an existing app

Keep your existing scheduler, login and task history. Birdsong can supply
the live part of a dashboard, such as how many agents need attention.
From this checkout with Go installed, run

```sh
birdsong subscribe --events attention --json | go run examples/go-attention/main.go
```

The [Go example](examples/go-attention/main.go) uses only the standard library.
It replaces its counts on each baseline and applies each batch together.
When the stream ends, discard the counts and reconnect for a fresh baseline.
Clearing a request doesn't establish that anyone approved it.

Rust applications that already have their own transport can embed
[ruthere](https://github.com/forest-rs/ruthere) directly for leases, visibility
and replication. Birdsong adds the coding-agent hooks, collector and CLI.

The collector keeps observations in memory. Prompts, transcripts, command
bodies and tool output stay out of the roster. Other processes running as
your user can read and publish activity.

- [CLI reference](docs/cli.md) covers filters, JSON, limits and troubleshooting.
- [Connect another harness](docs/report.md) with `birdsong report`.
- [Upgrading](docs/cli.md#upgrading) covers collector and plugin changes.

## Development

From a checkout with Rust 1.89 or newer, run `./scripts/demo.sh` for a
temporary roster with sample activity. No agent account is needed.
Install from source with `cargo install --locked --path crates/birdsong`
and run `birdsong install --all` from the checkout to use it as the
marketplace. Keep that checkout available while it is registered.

- [Rust workspace](https://github.com/forest-rs/birdsong/tree/main/crates/birdsong) contains one CLI binary. `event` adapts host
  JSON, `collector` owns state, `ipc` handles both transports and `view`
  produces terminal and machine-readable results. The `plugins` module
  uses the Codex and Claude CLIs and manages the Antigravity bundle directly.
- [Codex](plugins/codex/birdsong), [Claude Code](plugins/claude/birdsong)
  and [Antigravity](plugins/antigravity/birdsong) packages carry host-specific
  manifests, hooks and the roster skill.
- [Changelog](CHANGELOG.md) tracks user-facing changes.
  [Contributing](CONTRIBUTING.md) lists the local checks.

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
