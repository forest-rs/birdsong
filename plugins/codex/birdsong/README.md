# Birdsong for Codex

Install the CLI from the Birdsong repository with `cargo install --locked --path crates/birdsong`.
Start `birdsong serve` in another terminal. From the repository root, run

```sh
codex plugin marketplace add .
codex plugin add birdsong@birdsong-local
```

Start a new session and review the plugin hooks in `/hooks` before trusting them.
The host must find `birdsong` on its PATH. The hooks share a local workspace name,
session handle and activity. Set `BIRDSONG_FILES=1` before starting Codex to include
relative paths for supported edits. Prompts, command text and file contents stay
out of the collector. Use `birdsong who --repo . --json` to check the result.
