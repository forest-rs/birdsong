# Reporting from any harness

An adapter translates a host event into one small observation, runs
`birdsong report <host>`, writes one JSON object to stdin and closes it.
Adapters can ship independently in any language. They need the Birdsong
executable on PATH and the same `BIRDSONG_HOME` as the running collector.

## Try it

Start `birdsong serve`, then run this from another terminal in a checkout.
The example uses Python's standard library to handle paths with spaces or
quotes. It simulates a tool called `example-agent`.

```python
import json
import os
import subprocess

def report(phase, **fields):
    event = dict(version=1, session_id="demo-1", cwd=os.getcwd(),
                 phase=phase, **fields)
    result = subprocess.run(
        ["birdsong", "report", "example-agent", "--json"],
        input=json.dumps(event), text=True, capture_output=True, timeout=2,
    )
    return json.loads(result.stderr if result.returncode else result.stdout)

print(report("working", edits=["src/lib.rs"]))
subprocess.run(["birdsong", "who", "--repo", "."], check=True)
print(report("ended"))
```

Run with `BIRDSONG_FILES=1` to see the file. In a real adapter, let the
user choose whether to share filenames. Keep reporting best effort so a
missing CLI, timeout or offline collector never blocks work.

## Version 1

Use a stable host name such as `opencode`, `pi` or `my-team.agent`.
Names match `[a-z][a-z0-9._-]{0,63}` in full. They appear verbatim in
`session.host` in JSON. Host names are self-reported. The names `codex`,
`claude` and `antigravity` share identity with the corresponding built-in hooks.

```json
{
  "version": 1,
  "session_id": "run-42",
  "cwd": "/work/my-project",
  "phase": "editing",
  "edits": ["src/main.rs"]
}
```

| Field | Meaning |
| --- | --- |
| `version` | Required integer `1`. |
| `session_id` | Required nonblank string, unique across concurrent sessions of this harness. Keep it stable across turns. |
| `cwd` | Required absolute path of an existing directory. The nearest Git checkout sets the workspace. Outside Git the directory itself is the workspace. |
| `phase` | Required string from the table below. |
| `agent_id` | Optional nonblank string distinguishing a child within a session. Omit or send `null` for the parent. |
| `edits` | Optional array of recently edited paths relative to `cwd`. Defaults to an empty array. |

Send only these fields. Birdsong rejects unknown fields, unsupported versions,
invalid phases and input over 4 MiB. Keep prompts, command bodies, patches
and tool output out of the payload. Birdsong converts IDs to local handles
and derives the workspace before contacting the collector. Keep using your
original IDs on subsequent calls.

| Phase | When to send |
| --- | --- |
| `ready`, `working` | Session started, or a turn is in progress. |
| `reading`, `editing`, `running_tool` | Observed tool activity. Use `edits` for actual changes only. |
| `permission_requested`, `failed` | Show the session in `birdsong attention` until a subsequent phase replaces it. |
| `idle`, `interrupted` | A turn stopped while the session remains available. |
| `ended` | Remove this child if `agent_id` is set. Otherwise remove the session and all its children. Omit edits. |

The collector timestamps observations on arrival. Send events in order.
Repeating a phase refreshes the session lease. Edits have a separate,
shorter lifetime. Omitted edits do not refresh old ones. An adapter that
cannot observe session termination can let the lease expire.

### File sharing

Birdsong accepts up to 32 paths per event. Each must be relative, at most
512 UTF-8 bytes, and free of control characters and `..` components. With
`--files` or `BIRDSONG_FILES=1`, Birdsong resolves paths within the
workspace and deduplicates them. An invalid edit rejects the entire report.
With sharing off, Birdsong checks the input shape and discards paths before
contacting the collector. A report with sharing off clears earlier edit
observations for that actor. Changing workspaces also clears them.

### Responses

Success exits with code 0 and is silent by default. With `--json`, stdout
carries the versioned success envelope. Its `data` contains `session`
(local handles), `phase`, `edits` (accepted path count), `removed` (retracted
entry count) and `sequence` (collector sequence). A repeated observation advances the sequence so replicas can
update their clocks. Consumers should compare phases before notifying users.

On failure, `--json` writes the error envelope to stderr. Exit code 2
indicates CLI usage errors. Exit code 1 indicates a rejected report or a
collector failure. Inspect `error.code` for values such as `invalid_input`,
`unavailable` or `capacity`. Use `birdsong status --json` to check connectivity
and `birdsong who --json` to verify delivery. Plugin installation and
`doctor`'s plugin checks cover the first-party hosts only.
