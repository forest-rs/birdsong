# One roster for several machines

Build this branch with `cargo build --locked --features lan`. Run the
resulting `target/debug/birdsong` (on Windows, `birdsong.exe`). The released
0.1.0 binaries are local only. The default build still uses a Unix socket.

## Start the collector on macOS or Linux

```sh
birdsong serve --watch --listen 192.168.1.20:4433
```

Use the collector's own LAN address and a free UDP port. The Unix socket
continues to work. Without `--listen`, the collector opens no network port.

The collector prints a SHA-256 certificate fingerprint on stderr and creates
a private 32-byte `lan.key` under `BIRDSONG_HOME` (default `~/.birdsong`).
Copy **only lan.key** over a trusted channel into the other machine's
Birdsong home. Keep `identity.key` local. On Unix use mode 0700 on the directory
and 0600 on the file. On Windows use a directory accessible only to your
account under `%USERPROFILE%\.birdsong`. Birdsong does not check Windows ACLs.

## Connect from another machine

Set these in the environment that launches the CLI and your coding harness.
Replace the example address and pin with the values from your collector.

```sh
export BIRDSONG_REMOTE=192.168.1.20:4433
export BIRDSONG_PIN='<fingerprint printed by serve>'
export BIRDSONG_DEVICE=laptop
birdsong status
birdsong watch
```

In PowerShell use the same variables. Native Windows supports the network
client. The packaged hook commands still require a POSIX shell.

```powershell
$env:BIRDSONG_REMOTE = '192.168.1.20:4433'
$env:BIRDSONG_PIN = '<fingerprint printed by serve>'
$env:BIRDSONG_DEVICE = 'desktop'
birdsong who --json
```

Use a stable, unique device name (1–32 ASCII letters, digits, hyphens or
underscores). It appears next to the workspace name. Device-specific handles
keep equal paths and session IDs on different machines separate. `--repo`
matches a checkout on the reporting machine. Run `who` without filters to see
all devices. File reporting remains opt-in. The CLI also accepts `--remote`
for a single invocation. Unset `BIRDSONG_REMOTE` to go back to local use.

## Trust and lifetime

Use this for your own trusted machines. Anyone with the pairing key can
read the whole roster and publish observations. Device labels are self-reported.
The collector timestamps and expires observations. A connection closing never
removes a session immediately. The next connection starts with a fresh roster.

Each collector start creates a new certificate. Verify its fingerprint through
a trusted channel and update `BIRDSONG_PIN` on clients. A connection failure
never silently redirects an event to another collector. To revoke all pairings,
stop the collector, remove its `lan.key`, restart and pair again.
