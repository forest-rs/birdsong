# Birdsong for Claude Code

Install the CLI from the Birdsong repository with `cargo install --locked --path crates/birdsong`.
Start `birdsong serve` in another terminal. From the repository root, run

```sh
claude --plugin-dir ./plugins/claude/birdsong
```

Use `/hooks` to check the active handlers.
The host must find `birdsong` on its PATH. The hooks share a local workspace name,
session handle and activity. Set `BIRDSONG_FILES=1` before starting Claude Code to include
relative paths for supported edits. Prompts, command text and file contents stay
out of the collector. Use `birdsong who --repo . --json` to check the result.
