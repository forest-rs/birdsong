# One roster for several machines

Build this branch with `cargo build --locked --features lan`. Run the
resulting `target/debug/birdsong` (on Windows, `birdsong.exe`). The released
0.1.0 binaries are local only. The default Cargo build still uses a Unix socket.
New release archives include the LAN feature on macOS, Linux and x86-64
Windows. Extract the archive and add its `bin` directory to PATH. Only
macOS and Linux can host the collector.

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

## Find the collector by name

To opt into multicast DNS, start the collector with a short, non-sensitive
name. Choose one unique on the LAN. Use ASCII letters, digits and internal
hyphens, up to 32 characters.

```sh
birdsong serve --listen 192.168.1.20:4433 --advertise studio
```

On another machine on the same network, keep the pairing key, pin and
device settings above. You can list candidates before pairing.

```sh
birdsong discover
birdsong discover --timeout-ms 3000 --json
birdsong --remote '@studio' watch
```

You can also set `BIRDSONG_REMOTE` to `@studio`. Each command does a fresh
lookup. Birdsong keeps listening for new addresses while it tries up to
eight distinct candidates in parallel. Discovery and connection setup share
a 1.5 second deadline. Only the first connection that verifies the pin gets
the pairing token and request. If multicast is blocked or slow, use the
explicit address.

Anyone on the network can see or announce a service. Birdsong advertises
`_birdsong._udp.local.` with the chosen name, address, port and two TXT
fields (`v=1`, `transport=webtransport`). Discovery supplies no keys or pins.
The JSON result maps unverified names to candidate addresses.

## Trust and lifetime

Use this for your own trusted machines. Anyone with the pairing key can
read the whole roster and publish observations. Device labels are self-reported.
The collector timestamps and expires observations. A connection closing never
removes a session immediately.

Established LAN `watch` and `subscribe` readers retry a dropped connection
up to five times with increasing delays. Each retry uses the same pin,
device and workspace filter. A successful reconnect replaces the entire
view with a fresh baseline, even when empty. Changes during a gap can be
missed. Initial connection failures, rejected credentials and one-shot
requests (including reports) do not trigger automatic retries.

The collector stores its certificate and private key in `lan-identity.pem`
(mode 0600). **Never copy this file to clients.** Restarts reuse the same
pin while the certificate is valid. WebTransport pins allow at most 14 days
of validity. If a long-running collector stops accepting new connections
after that window, restart it to renew the expired certificate. Verify the
new fingerprint through a trusted channel and update `BIRDSONG_PIN` on clients.
To rotate early, stop the collector and move the PEM file aside.

A connection failure
never silently redirects an event to another collector. To revoke all pairings,
stop the collector, remove its `lan.key`, restart and pair again.
