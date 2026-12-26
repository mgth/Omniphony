# Security policy

## Reporting a vulnerability

Please report security problems **privately**, through GitHub's private
vulnerability reporting: the repository's **Security** tab, then **Report a
vulnerability**. Do not open a public issue or pull request for them, and do
not discuss them in public channels before a fixed release is out.

A report helps most with what is affected (engine, Studio, liborender, an
installer, the browser extension), the version, and the steps or input that
show the problem. You get an answer as soon as the report is read. A fix is
prepared in private and released, and then the advisory is published,
crediting you if you wish.

## Supported versions

Only the latest release receives security fixes. Integration builds are
for testing and get fixes through the next release.

## Security model, in short

What the project protects, so a report can say which promise it breaks:

- **The control port** (OSC, port 9000 by default) has no authentication.
  It listens on loopback only unless the user opens it to the network
  (`render.osc_bind: 0.0.0.0`). A datagram client on another machine, being
  unauthenticated, never reaches the controls that touch files, native code
  or the process: decoder bridges, paths, uploads, saving, restarting
  (`omniphony-renderer/OSC_PROTOCOL.md`, *Listening address*). A process on
  the same machine is trusted to drive the engine.
- **The authenticated listener** (`render.remote_control_port`, 0 by
  default: off) is how another machine gets more than that. Once a port is
  set it listens on every interface unless `render.remote_control_bind`
  narrows it. It speaks TLS 1.3, and clients pin the engine's self-signed
  certificate when they pair. A client is paired with a one-time code issued
  on the engine's machine (`orender pair`, or Studio's *Pair a device*
  section when Studio runs there), then authenticates each
  connection with its own token, which the engine keeps only as a hash. Each
  client has a role: `viewer`, `operator` or `admin`. An admin may, among
  other things, upload into the engine's file stores and use what is in
  them, save, reload, switch profiles, restart and quit. Its uploads include
  Lua render scripts, which the engine runs in the sandbox below: an admin
  is trusted with what the render plays, not with the machine. No role names
  a path, loads a decoder bridge, or sets the input pipe, the output file or
  the output backend. Failed codes and tokens are rate limited per address,
  and `orender pair --revoke <name>` (or Revoke in that section) withdraws a
  client and ends its connections. The engine's key and its client registry
  are private to the account that made them: an engine run by another account
  from the same config directory (a Windows service and a player's engine) has
  no listener of its own, and says so. While a player plays, the engine that
  yielded the control port to it keeps its listener and relays its clients
  to the player's engine over loopback; that engine holds each relayed
  session to its client's role, and the relay checks each packet as well.
  The TLS session ends at the relay: the loopback control port it relays to
  is this machine's, as it is for every local program. On Windows with the
  renderer service installed, only the service opens the listener: remote
  control needs the service running. The design, roles and threat model are in
  `docs/remote-control.md`. A paired client getting past its role or out of
  the Lua sandbox, or anyone getting in without a pairing, is a
  vulnerability.
- **Decoder bridges are native code**, loaded with the engine's own rights.
  The engine refuses a bridge on the network, one another user could have
  written, and a relative name resolved in the working directory
  (`omniphony-renderer/BRIDGE_API.md`), but it cannot tell a malicious bridge
  from a good one: only install bridges you trust. On Linux and macOS a
  bridge and every folder on its path, from the root down, are expected to
  belong to the user or to root and to be writable by their owner only
  (`0755`, or `0644` for the file); a folder with the sticky bit (`/tmp`)
  may be on the path. Group write access is refused unless the group is
  known to be the owner's alone, which it never is on a machine whose
  accounts come from a directory (LDAP, sssd) or whose account sources
  cannot be read. `chmod g-w` on what the refusal names settles it. The
  engine loads the file by the path it checked, with symbolic links
  resolved.
- **Lua render backends** run in a sandbox: no file, OS or module access, no
  bytecode, with memory and instruction limits.
- **The Windows service** runs under its own virtual account
  (`NT SERVICE\omniphony-renderer`), never LocalSystem.
- **Input files** (SOFA, WAV, layouts, filters, scripts) are read by the
  engine as bounded regular files and parsed defensively. Studio reads the
  files the user points it at the same way: a regular file only, opened
  without waiting on a pipe, and parsed defensively. What it reads whole
  (layouts, SOFA sets and their metadata, the `--cjk-font` and
  `--head-model` files) is refused past a size limit per kind
  (`bounded_file`). What it uploads into the
  engine's file stores is read from disk as it is sent, never held whole,
  and the engine refuses what is larger than the store takes. A malformed
  file should never crash the engine or Studio, and a pipe, a device or an
  oversized file named as an input should never hang Studio or exhaust its
  memory. If one does, report it.
