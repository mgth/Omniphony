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
  (`render.osc_bind: 0.0.0.0`). A client on another machine never reaches the
  controls that touch files, native code or the process: decoder bridges,
  paths, uploads, saving, restarting (`omniphony-renderer/OSC_PROTOCOL.md`,
  *Listening address*). A process on the same machine is trusted to drive
  the engine.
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
  engine as bounded regular files and parsed defensively. Studio parses them
  defensively too, but some of its readers do not bound their size or refuse
  what is not a regular file yet: layout files (`load_layout_file`, and
  `load_layouts` at startup), SOFA metadata (`sofa::file_meta`) and the SOFA
  upload to engines before contract revision 13 (`upload_to_renderer`). On
  the user's own machine these read only what the user points Studio at. A
  malformed file should never crash the engine or Studio. If one does, report
  it.
