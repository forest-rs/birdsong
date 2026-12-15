# Birdsong for Codex

Install the CLI from the Birdsong repository with `cargo install --locked --path crates/birdsong`.
Start `birdsong serve` in another terminal. From the repository root, run

```sh
codex plugin marketplace add .
codex plugin add birdsong@birdsong-local
```

If you installed the **Codex plugin 0.1.0**, refresh it with
`codex plugin add birdsong@birdsong-local` after updating this checkout.
Version 0.1.1 explicitly registers the hook file. Earlier installs could
show the roster skill without reporting activity.

Start a new session and review the plugin hooks in `/hooks` before trusting them.
The host must find `birdsong` on its PATH. The hooks share a local workspace name,
session handle and activity. Set `BIRDSONG_FILES=1` before starting Codex to include
relative paths for supported edits. Prompts, command text and file contents stay
out of the collector. Use `birdsong who --repo . --json` to check the result.
