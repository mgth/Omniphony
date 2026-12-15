# omniphony-tracker

A small helper that reads a head tracker and outputs head orientation. It is
made to run as a child process of the Omniphony engine, which reads its
stdout (the protocol below), so the Bluetooth stack is never linked into the
engine. That integration is not in this release: the engine does not start
the helper yet, and no package ships it. What works today is the standalone
use, as an OSC sender (`--output osc`), built from this directory.

Sources:

- `nx`: the **Waves Nx Head Tracker** over Bluetooth LE, on Linux (BlueZ),
  Windows (WinRT) and macOS (CoreBluetooth).
- `sony`: the JSON feed of the third-party **Sony Head Tracker** app, one
  UTF-8 JSON datagram per sample on UDP `127.0.0.1:4243`.

## Build

```sh
cargo build --release                        # both sources
cargo build --release --no-default-features  # sony only: no btleplug, tokio or D-Bus
```

On Linux the `nx` feature (on by default) needs the D-Bus development files
(`libdbus-1-dev` + `pkg-config` on Debian/Ubuntu, `dbus` on Arch). On
Windows and macOS it needs nothing beyond the Rust toolchain.

The Studio's release packages and archives ship the helper next to `orender`,
and the mpv-omniphony player next to `mpv`: where the engine looks for it, so
there is nothing to build for a release install. An `orender` running as a
Windows service starts no helper.

## Usage

```sh
omniphony-tracker run --source nx|sony --output stdio|osc [options]
```

| option | default | meaning |
|--------|---------|---------|
| `--source nx\|sony` | (required) | which tracker to read |
| `--output stdio\|osc` | `stdio` | line protocol on stdout, or OSC over UDP |
| `--nx-address ADDR` | discover by name | nx: force the device by its MAC address (on macOS, the identifier the Mac gives it), as a run by name logs it |
| `--nx-name TEXT` | `nx tracker` | nx: substring of the advertised name (case-insensitive) |
| `--nx-scan-secs N` | `10` | nx: length of each scan before retrying |
| `--nx-rate HZ` | `50` | nx: notification rate requested from the tracker (useful 20–100) |
| `--sony-port PORT` | `4243` | sony: UDP port on 127.0.0.1 (`0` = any free port) |
| `--osc-target HOST:PORT` | `127.0.0.1:9000` | osc: destination (a real port: `0` is refused) |
| `--osc-address ADDR` | `/gamerotationvector` | osc: address (same for both sources): `/`-separated parts of printable ASCII, without space or `# * , ? [ ] { }` |
| `--max-hz HZ` | `60` | osc: send-rate cap; the latest pose held back is sent when its interval is over |
| `--smoothing S` | `0` | osc: exponential smoothing in [0, 0.9999] (each sample moves the output `1 - S` of the way) |
| `--recenter-on-start` | off | osc: take the startup heading as forward |

The nx options also accept the old `nxosc` spellings (`--address`, `--name`,
`--scan-secs`, `--rate`). `-v` / `-vv` or `RUST_LOG` raise the log level; logs
always go to stderr.

With `--output osc` the quaternion is sent as four floats `x y z w` on
`--osc-address` (what `nxosc run --profile omniphony` did); press Enter to
recenter (forward = the heading of the latest sample when Enter is pressed;
before the first sample of a stream, or once the stream has been silent for
2 s, the next sample; looking straight up or down, within 1°, there is no
heading, and the recenter waits for a sample that has one). An IPv4 broadcast
target (e.g. `192.168.1.255:9000`) is allowed. Set the engine's head-tracking OSC
address to the same value. Only the newline counts on stdin, from a terminal
or a pipe. Started in the background of a shell (`... &`), the helper keeps
tracking and leaves the terminal alone; Enter works once it is brought to
the foreground (`fg`).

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

Stdin and stdout are meant to be the pipes a supervisor creates for its
child (`std::process::Stdio::piped()` or the like): byte pipes, blocking or,
on Unix, nonblocking. Other kinds are not part of the contract: on Windows a
pipe in `PIPE_NOWAIT` mode or in message mode, on any system a socket that
must be watched for its peer's orderly close.

Lifetime: **stdin reaching EOF is the signal the helper is guaranteed to
follow**: it exits with code 0 (the engine keeps the write end of the
child's stdin, so the helper dies with the engine even if the engine is
killed). It also exits on SIGINT / SIGTERM / SIGHUP / Ctrl-C (one it was
started with ignored, as by `nohup`, stays ignored; one it was started with
blocked is unblocked), and when the reader of
a stdout pipe is gone, at once even while idle. On a stdout that is a
socket, a peer that leaves is noticed at the next write that fails, not
before: a half-closed peer (a TCP FIN) is not taken as the end, so stdin's
EOF is the lifetime signal there. On exit it releases the BLE link or the UDP
socket; if that orderly shutdown has not finished within 1 s (e.g. a
Bluetooth backend call that never returns), the process exits anyway, with
the same code. A fatal error (port already bound, no Bluetooth adapter) is
reported as an `error` status followed by a non-zero exit; a stdout that
cannot be written for another reason than a reader gone (a full disk) also
ends the helper with a non-zero exit. Retrying is the caller's job.

On Unix the pipes may be nonblocking: an empty stdin whose writer is alive
is not an end, and a reader of stdout or stderr that pauses is waited for. While
stdout is not read the helper keeps the newest lines (32): the oldest poses
go first, then the statuses a later one replaced, and never the `stale` (or
other non-`receiving` status) that separates two streams of poses.

## Sources in detail

### `nx` (Waves Nx Head Tracker)

On Linux the source needs BlueZ installed and running (`bluetoothd`, the
`bluez` package; release packages do not install it). Pair and trust the
tracker once with `bluetoothctl` (`power on`, `scan on`,
`pair <MAC>`, `trust <MAC>`); `trust` lets it reconnect after sleep. The
helper talks to BlueZ over D-Bus and needs no extra privileges.

BlueZ's `Disconnect` drops the link for every application, so the helper only
releases a link its own request brought up, as BlueZ's answers and signals
show it; a link found up, or brought up by another application (another
helper streaming from the same tracker), is left up. Its notification
registration, made on a bus connection of its own, goes with that connection
whenever it leaves a tracker; it never sends `StopNotify`, which would also
close a socket another application acquired.

Two things are the tracker's, not each helper's, when several helpers (or
other applications) share one tracker:

- **The rate.** The start command sets the tracker's one output rate: the last
  helper to start sets it for all (`--nx-rate 20` on a second helper slows the
  first one to 20 poses per second), and it stays so after that helper exits.
- **The link.** When the helper whose request brought the link up leaves, it
  releases the link, and every other client on it loses it too: one that
  asked for the same link meanwhile (BlueZ answered it "in progress") as well
  as one that joined the stream once it was running. They have to connect
  again.

The helper never powers a Bluetooth controller on: one switched off is skipped
(its status says so) until it is switched on again. Link state, poses and
advertisements are taken only from BlueZ itself (the current owner of
`org.bluez`, on the device's own objects): other applications cannot make the
helper drop or release a link, output a pose, or take a sleeping tracker for
an awake one.

On Windows the helper connects to the tracker it hears, or to the one the
system holds connected. Whether the tracker has to be paired first is not
settled yet (it is on Linux): if the connection is refused (access denied),
pair it once in Settings (Bluetooth & devices, Add device). Windows shares a
tracker's link between the applications that use it: the helper's connection
is its own, and closing it never takes the link from another application. It
always releases what it holds when it leaves a tracker, and on exit: while
held, with its notifications subscribed, Windows may bring the link back
whenever the tracker advertises. A tracker that sleeps is not waited on as a
pending connection: each attempt ends (the tracker unreachable, or cut short
at 15 s on drivers that never answer), and the helper asks again two seconds
later until it wakes. A tracker another application holds connected has
stopped advertising; the helper finds it among the devices Windows holds
connected, by its Nx service, and by the name Windows has for it when
`--nx-name` is not the default. The tracker's one output rate is still
shared, as above. The helper never unsubscribes explicitly, which would
write the tracker's notification configuration off for every application:
its subscription goes with its hold on the device.

On macOS the helper connects to the tracker it hears, or to one the system
holds connected (found by its Nx service, and by the name macOS has for it
when `--nx-name` is not the default). macOS shows no device's MAC address:
`--nx-address` takes the identifier the Mac gives the tracker, a UUID that
the helper logs once it finds the tracker by name, and that is this Mac's
own. The system asks once whether the application that starts the helper
(the terminal, or the engine's host) may use Bluetooth, and the helper waits
for the answer. Refused, there or later in System Settings, the helper ends
with an `error` status that says where to allow it (System Settings, Privacy
& Security, Bluetooth); allowed later, it has to be started again. A radio
the helper cannot use (switched off, none) is not scanned, and its status
says so.

The application asked is the one macOS holds responsible for the helper: the
Studio's app when the Studio started the renderer, the player's app when the
engine runs in a player opened from the Finder, and the terminal application
when the helper, `orender` or a player's executable is started from a shell.
It must say why it uses Bluetooth (`NSBluetoothAlwaysUsageDescription` in its
`Info.plist`): for one that does not, macOS ends the helper at its first
Bluetooth use instead of asking, and the engine sees the helper exit. The
Studio's app and the mpv-omniphony app say it (the Studio's app does not ship
the helper yet; mpv-omniphony's does). From a shell, the terminal application
is the one asked, and the one to allow in System Settings → Privacy &
Security → Bluetooth; a terminal that declares no use of Bluetooth (an
editor's built-in one, for instance) may not be able to run it at all.

Like Windows, macOS shares a tracker's link between the
applications that use it, and the helper's connection is its own: it
cancels it whenever it leaves a tracker, and on exit, and never
unsubscribes explicitly. A tracker that sleeps is waited on as a pending
connection, with no time limit when it is asked for by address (by name,
the helper scans again after 20 s, for another tracker too). When the
system ends an attempt itself (a refusal, a failed pairing), the status
gives its reason and the helper looks for the tracker again. The
tracker's one output rate is still shared, as above.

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
`127.0.0.1` only, without `SO_REUSEADDR`, so a port held by another
consumer, on the loopback or on every address, is a clear error rather than
a silent share. On Windows, which would let a loopback bind take the traffic
of a consumer listening on every address, the helper binds the loopback
with `SO_EXCLUSIVEADDRUSE`, then looks in the system's table of UDP
endpoints for an owner of the port on every address, and gives the port up
if there is one. It never binds every address itself. A consumer that comes
later may still listen on every address, but without the helper's loopback
traffic.

The `stale` boundary is judged on when the helper reads a datagram, not on
when it arrived: a helper that was not scheduled for a while (suspended)
may read a backlog from both sides of a silence as one stream (tracked in
#924).

## Credits and license

- Nx source: ported from mgth/nx-tracker-osc (`nxosc`).
- Sony source: decoder adapted from the contribution by PhorusYu in
  mgth/Omniphony PR 893 and PR 895.

GPL-3.0-or-later.
