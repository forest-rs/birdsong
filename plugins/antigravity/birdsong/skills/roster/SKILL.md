---
name: roster
description: Check which local agents have recently worked in this checkout, which files have overlapping edits, or which sessions reported failures or permission requests.
---

Use the installed Birdsong CLI from the relevant checkout. These queries are read-only.

- Start with `birdsong who --repo . --json`.
- For a specific path, run `birdsong who --repo . --file '<relative path>' --json`.
- For recent edit overlap, run `birdsong conflicts --repo . --json`.
- For observed Cargo or Git locks, run `birdsong locks --repo . --json`. Treat `possible_contention` as a hint. It cannot identify the owner or prove a wait.
- For the latest requests and failures, run `birdsong attention --repo . --json`.

Report the host, session handle, observed phase and age. A recent edit is evidence of activity, never a lock. An empty roster can mean missing hooks or expired signals. Filenames require opt-in. Permission requests may already have been resolved.

If a query fails, inspect the error code on stderr and run `birdsong status --json`. Tell the user when the collector is unavailable. Do not start services, publish synthetic presence or change installation settings as part of a lookup.
