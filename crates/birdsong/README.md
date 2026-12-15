# Birdsong

See what Codex, Claude Code and other coding agents are doing in a shared
checkout. Birdsong keeps a local, in-memory roster. Prompts and tool output
stay out of it. Reporting filenames is opt-in.

## Install the CLI

On macOS or Linux with Rust 1.89 or newer, run

```sh
cargo install birdsong --locked
birdsong serve --watch
```

Leave the collector running. Make sure your agents can find `birdsong` on PATH.

## Connect agents

Cargo installs the CLI. To add the plugins, download the
[0.1.0 source archive](https://github.com/forest-rs/birdsong/archive/refs/tags/v0.1.0.tar.gz)
and extract it to a permanent location. In a second terminal, run these
commands from the extracted directory.

```sh
birdsong install --all
birdsong doctor
```

Start a new agent session, review Birdsong in `/hooks` and send a prompt.
Check that the session appears in the roster.

[CLI reference](https://github.com/forest-rs/birdsong/blob/v0.1.0/docs/cli.md) ·
[Other harnesses](https://github.com/forest-rs/birdsong/blob/v0.1.0/docs/report.md) ·
[Prebuilt binaries with plugins](https://github.com/forest-rs/birdsong/releases/tag/v0.1.0)
