# omniphony-tracker

A small helper that reads a head tracker and outputs head orientation. It is
made to run as a child process of the Omniphony engine, which reads its
stdout (the protocol below), so the Bluetooth stack is never linked into the
engine. That integration is not in this release: the engine does not start
the helper yet, and no package ships it. What works today is the standalone
use, as an OSC sender (`--output osc`), built from this directory.

Sources:

- `nx`: the **Waves Nx Head Tracker** over Bluetooth LE (BlueZ on Linux).
- `sony`: the JSON feed of the third-party **Sony Head Tracker** app, one
  UTF-8 JSON datagram per sample on UDP `127.0.0.1:4243`.

## Build

```sh
cargo build --release                        # both sources
cargo build --release --no-default-features  # sony only: no btleplug, tokio or D-Bus
```

The engine looks for the helper only where it is installed: next to the
running executable, next to the engine library (the directory it was
loaded from, so a standalone `liborender` archive loaded by its absolute
path finds the helper beside it, then the directory of `$ORENDER_LIBRARY`),
in the per-user engine directory, then on `PATH` (see `omniphony-renderer/BINAURAL.md`). There is
no config or control setting for its path. To run a build of your own, set
`ORENDER_TRACKER_HELPER` to its full path in the environment of the process
that runs the engine (`orender`, or the player), e.g.
`ORENDER_TRACKER_HELPER=$PWD/target/release/omniphony-tracker orender …`.
A Windows service ignores it, and starts only the helper installed next to
its own executable, and only when that file and every folder on its path
can be modified by administrators alone.

On Linux the `nx` feature (on by default) needs the D-Bus development files
(`libdbus-1-dev` + `pkg-config` on Debian/Ubuntu, `dbus` on Arch).

## Usage

```sh
omniphony-tracker run --source nx|sony --output stdio|osc [options]
```

| option | default | meaning |
|--------|---------|---------|
| `--source nx\|sony` | (required) | which tracker to read |
| `--output stdio\|osc` | `stdio` | line protocol on stdout, or OSC over UDP |
| `--nx-address ADDR` | discover by name | nx: force the device by MAC address (on macOS: the peripheral UUID `scan` shows) |
| `--nx-name TEXT` | `nx tracker` | nx: substring of the advertised name (case-insensitive) |
| `--nx-scan-secs N` | `10` | nx: length of each scan before retrying |
| `--nx-rate HZ` | `50` | nx: notification rate requested from the tracker (useful 20–100) |
| `--sony-port PORT` | `4243` | sony: UDP port on 127.0.0.1 (`0` = any free port) |
| `--osc-target HOST:PORT` | `127.0.0.1:9000` | osc: destination (a real port: `0` is refused) |
| `--osc-address ADDR` | `/gamerotationvector` | osc: address (same for both sources): `/`-separated parts of printable ASCII, without space or `# * , ? [ ] { }` |
| `--max-hz HZ` | `60` | osc: send-rate cap; the latest pose held back is sent when its interval is over |
| `--smoothing S` | `0` | osc: exponential smoothing in [0, 1) |
| `--recenter-on-start` | off | osc: take the startup heading as forward |

The nx options also accept the old `nxosc` spellings (`--address`, `--name`,
`--scan-secs`, `--rate`). `-v` / `-vv` or `RUST_LOG` raise the log level; logs
always go to stderr.

With `--output osc` the quaternion is sent as four floats `x y z w` on
`--osc-address` (what `nxosc run --profile omniphony` did); press Enter to
recenter (forward = current heading). Set the engine's head-tracking OSC
address to the same value. Only the newline counts on stdin, from a terminal
or a pipe. Started in the background of a shell (`... &`), the helper keeps
tracking and leaves the terminal alone; Enter works once it is brought to
the foreground (`fg`).

Nx diagnostics (with the `nx` feature):

```sh
omniphony-tracker scan [--secs 5]       # list BLE devices, the tracker marked
omniphony-tracker battery               # battery level
omniphony-tracker gatt                  # full GATT table, read-only
omniphony-tracker probe --rate 100      # write the start command, measure the rate
omniphony-tracker probe --sweep 50:100:5
omniphony-tracker kick [--no-rearm]     # try to revive a stalled stream
```

`battery`, `gatt`, `probe` and `kick` take `--address`, `--name` and
`--scan-secs`. They work beside a running helper, on the link it holds, and
leave that link up. A diagnostic whose link is lost while it reads or counts
fails without a figure or a verdict; so does one whose tracker's services are
not resolved within 10 s. `probe --stop` follows the stream until it falls
quiet, so a stop obeyed some time after its acknowledgement is reported as a
stop, with the delay; `kick` reports a rate that rose or fell between its two
windows, and `no change` only within its margin. A sweep names 1 to 64 rates.

## stdio protocol (`--output stdio`)

One event per line on stdout, flushed per line; nothing else is written to
stdout.

- **Pose**: `P <x> <y> <z> <w>`, a unit quaternion as plain decimals (never
  exponent notation), in the tracker's own sensor frame. The engine's
  three-pose calibration maps that frame to the listener.
- **Status**: `S <json>`, one object, emitted on every change (not per
  sample):

  ```json
  {"state":"receiving","device":"nx tracker","battery":80,"message":null}
  ```

  `state` is one of:

  | state | meaning |
  |-------|---------|
  | `starting` | process started |
  | `scanning` | nx: looking for the tracker (`message` says if it was not found) |
  | `connecting` | nx: bringing up the link (waits while the tracker sleeps) |
  | `waiting` | nx connected / sony socket open, no sample yet (sony: `message` is `listening on 127.0.0.1:<port>`) |
  | `receiving` | valid samples arriving |
  | `stale` | no valid sample for 2 s; no pose is invented meanwhile. Always printed before the pose that resumes after such a silence: poses on either side of a `stale` are two streams, which the engine never combines in a recenter or a calibration |
  | `error` | fatal error, `message` explains; the process then exits non-zero |

  `device` (string or null) is the tracker's name or address (nx) or the
  `device` field of the feed (sony): the last one given while the stream
  lasts (packets may omit it), null again once it is `stale`. `battery` (number or null) is the nx
  battery percentage when the gauge answers sanely. `message` (string or
  null) is a human hint.

Lifetime: the helper exits with code 0 as soon as its stdin reaches EOF (the
engine keeps the write end of the child's stdin, so the helper dies with the
engine even if the engine is killed), on SIGINT / SIGTERM / Ctrl-C, or when
the reader of stdout is gone. On exit it releases the BLE link or the UDP
socket; if that orderly shutdown has not finished within 1 s (e.g. a
Bluetooth backend call that never returns), the process exits anyway, with
the same code. A fatal error (port already bound, no Bluetooth adapter) is
reported as an `error` status followed by a non-zero exit; a stdout that
cannot be written for another reason than a reader gone (a full disk) also
ends the helper with a non-zero exit. Retrying is the caller's job.

On Unix the pipes may be nonblocking (not on Windows, where a pipe in
`PIPE_NOWAIT` mode is not supported): an empty stdin whose writer is alive is not an
end, and a reader of stdout or stderr that pauses is waited for. While
stdout is not read the helper keeps the newest lines (32): the oldest poses
go first, then the statuses a later one replaced, and never the `stale` (or
other non-`receiving` status) that separates two streams of poses.

## Sources in detail

### `nx` (Waves Nx Head Tracker)

Pair and trust the tracker once with `bluetoothctl` (`power on`, `scan on`,
`pair <MAC>`, `trust <MAC>`); `trust` lets it reconnect after sleep. The
helper talks to BlueZ over D-Bus and needs no extra privileges.

The `a015` notification carries a unit quaternion as four little-endian
`int16` in Q1.14 (`x, y, z, w`) followed by a constant `00 03`. The start
command written to `a011` is `[rate u32 LE, 0x01]`. When the tracker dozes the
link usually stays up: the helper holds it (status `stale`) and resumes when
it is moved or its button is short-pressed, reconnecting only when the link
really drops. A tracker that connects but never streams usually has flat
batteries; the status message says so.

### `sony` (Sony Head Tracker app)

Datagrams are JSON with schema `version` 2: `quaternion` = `[w, x, y, z]`,
optional `device` string, unknown fields ignored. A datagram is rejected when
it is over 8192 bytes, is not valid UTF-8 or not valid JSON (anywhere, the
fields that are not read included), has another version, or has a quaternion
that is not four finite numbers with a non-degenerate norm; the quaternion is
normalised and reordered to `x, y, z, w`. A `device` that is not a string is
skipped like an unknown field: it never costs the pose. The socket binds
`127.0.0.1` only, without `SO_REUSEADDR` (on Windows with
`SO_EXCLUSIVEADDRUSE`), so a port held by another consumer, on the loopback
or on every address, is a clear error rather than a silent share.

## Credits and license

- Nx source: ported from mgth/nx-tracker-osc (`nxosc`).
- Sony source: decoder adapted from the contribution by PhorusYu in
  mgth/Omniphony PR 893 and PR 895.

GPL-3.0-or-later.
