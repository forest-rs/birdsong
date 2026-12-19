# Contributing to Birdsong

Use Rust 1.89 or newer on macOS or Linux. Keep the workspace lockfile
committed.

## Local checks

```sh
cargo fmt --all --check
taplo fmt --check --diff
typos
bash .github/copyright.sh
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --document-private-items --locked
./scripts/demo.sh
```

The integration test runs the actual hook commands and CLI against a temporary
Unix socket. It needs no model, account or network service. Unit tests use a
logical clock so expiry checks need no sleeps.

## Changing an adapter

For a new harness, start with the [v1 reporting guide](docs/report.md).
An external adapter can live in its own repository and invoke
`birdsong report <host>` without any changes here.

Keep host-specific event parsing in `event.rs` and policy in `collector.rs`.
Use synthetic hook inputs. Never check in real transcripts, prompts or local
paths. Cover the reporting-disabled case and the collector-unavailable case.
Test JSON changes with a real CLI invocation and keep all roster skills in sync.

With the host CLIs installed you can check the packages without changing
your normal plugin configuration.

```sh
claude plugin validate --strict plugins/claude/birdsong
claude plugin validate --strict .claude-plugin/marketplace.json
(
    export CODEX_HOME="$(mktemp -d)"
    trap 'rm -rf -- "$CODEX_HOME"' EXIT
    codex plugin marketplace add .
    codex plugin add birdsong@birdsong-local
    codex plugin list --marketplace birdsong-local --json
)
```

Update the relevant plugin version when changing an installed package so
the host can refresh its cached copy. Keep its major and minor version aligned
with the CLI. Each plugin can advance its patch independently. Record
user-visible changes in the [repository changelog](CHANGELOG.md).

## Release archives

Run `./scripts/package.sh --check` to test packaging in a temporary directory.
Run `./scripts/package.sh` from a clean checkout (Git Bash on Windows)
to build and smoke-test the LAN-enabled archive under `target/dist/`.
Windows ships a network client. Test the pinned client with
`cargo test --locked --features lan --test lan_client`. The CLI version must have a dated section in
the root changelog. Run the **Release archives** workflow on the same commit
as green CI. Download the five artifacts and verify the version and target
of each archive before publishing them with a SHA-256 checksum file under
one `vX.Y.Z` tag. The workflow only builds artifacts. It never publishes.

## Cargo release

The binary crate ships the CLI. The GitHub archives include all three plugins.
Check `cargo package -p birdsong --locked --list` and
`cargo publish -p birdsong --locked --dry-run` before publishing. After
release approval, run `cargo publish -p birdsong --locked` and verify
`cargo install birdsong --locked --version <version> --root <temporary-dir>`.
