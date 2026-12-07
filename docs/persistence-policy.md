# Persistence policy

What Omniphony remembers, where, and when. One rule decides it:

> **What changes how things look is kept the moment it changes. What changes
> what you hear, or how the engine behaves, is kept only when you press Save.**

Looks are cheap to get wrong and tedious to redo, so nobody should have to
confirm them: a panel width, a colour map or a camera angle survives a restart,
a crash or a kill. Sound is the opposite. A render setting written to disk
behind the user's back becomes the next session's starting point without their
say, so it waits in the engine, marked unsaved, until they either save it or
throw it away.

Every piece of state belongs to exactly one of the classes below. A new
setting, control or preference is classified **before** it is written, and its
class decides the plumbing.

## The classes

| Class | What it is | Stored in | Written when | Save button |
|---|---|---|---|---|
| **View** | How Studio (or the mpv overlay) shows things: layout, camera, toggles, colours, plots, tabs, test-tool settings, monitoring cadences | Studio: `studio-egui-prefs.json`. Engine: `config.yaml` for the cadences, `overlay-prefs.conf` for the overlay | At once (Studio debounces 600 ms); the engine's cadences where the file can take them | Never lights it, except an engine cadence the file cannot take at once ("Which profile a write lands in") |
| **App** | How Studio reaches and launches the engine: host, ports, auto-start, keep-alive, last folders | `osc_config.json` | At once (200 ms debounce) | Never lights it |
| **Render / engine** | Anything that changes what is heard or how the engine behaves: backend, layout, gains, delays, room correction filters, binaural, placement, input, output, latency, options, profiles | `config.yaml` | **Only** on `/control/save_config` | Lights it on a real change |
| **Action** | A button that writes a file it names: layout export, backend script save, SOFA upload, installing the service | The file the action names | On the click | Never lights it |
| **Transient** | Gestures and live-only state: mutes, the source bounds box, a manual head pose, test signals, subscriptions, resets, selections, open modals | Nowhere | Never | Never lights it |

### Exceptions, and why

An exception needs a reason stronger than convenience. These are the ones that
stand:

- **Head-tracker recenter and calibration** are written to `config.yaml` at
  once, as view state. They measure where the sensor sits on the listener's
  head, not a choice about the mix: a Save prompt after every recenter would be
  noise, and losing a calibration to a crash would be a chore. A capture the
  file cannot take at once is render state again: marked unsaved, written by
  the Save (when, in "Which profile a write lands in").
- **Monitoring cadences** (`metering/rate_hz`, `diag/rate_hz`) live in
  `config.yaml` because the CLI and the embedded engine both start from them,
  but they only shape what clients display, so they are view state. When a
  cadence write waits for the Save instead: "Which profile a write lands
  in".
- **The live-handoff sidecar** (`config.live.yaml`) carries the *unsaved*
  render state across an engine handoff (mpv track change, standby renderer
  resuming, a `/control/restart`) for up to ten minutes. It never touches
  `config.yaml`, and what it restores comes back unsaved. It is a relay, not a
  save.
- **A config file created by a write records `render.osc: true`.** With no
  config file, the engine embedded in a player runs with OSC on, so Studio can
  find it; a file without the key means off. Every write starts from
  `Config::load_for_update`, which, when the file does not exist yet, starts
  from that state, so whatever creates the file (the first Save, a view write,
  a profile operation) does not switch OSC off behind the user's back. It
  writes down what the engine already does, and never amends a file that
  exists.
- **Transient state that is published but never saved** is still broadcast to
  every client (a mute shows on every Studio), it just never dirties the
  config.
- **Selection, open help cards, modals, a paused plot, the SOFA "go online"
  consent** stay transient: restoring them would surprise more than help, and
  the consent is a privacy choice that should be asked again.

## How each class is wired

### Engine (`omniphony-renderer`)

A control handler returns `ControlEffects`, and the class picks its shape:

- **Render / engine** — `ControlEffects::dirty(notify)`: marks the config
  dirty, broadcasts `/state/config/saved = 0`, publishes the value. Nothing is
  written; `persist::store_live_into_config` must know the field, or the Save
  it lights cannot keep it. Mark dirty **only on a real change**: a client
  re-sending the current value (keepalives, echoes, slider settle) must cost
  nothing.
- **View** — `ControlEffects::view(notify, PersistOp::…)`: publishes, writes
  that one field at once, leaves the config clean (or, where the file cannot
  take it, leaves it unsaved: "Which profile a write lands in"). The targeted write amends a
  pending handoff sidecar instead of discarding it, so the user's *other*
  unsaved edits are neither committed nor lost.
- **Transient** — `ControlEffects::transient(notify)` when the state must reach
  other clients, `ControlEffects::default()` for a pure action.

Registry options (`/control/option`) are render state: dirty on a real change,
saved by the Save — the host's too (audio output, live input). Applying a
staged group (`/control/options/apply`, and its aliases `/control/input/apply`
and `/control/config/input/apply`) is transient: it hands the staged values to
the input and publishes the new state; the staged writes already lit the Save
button. Profile operations write the profile list, never the unsaved
edits: a switch discards them unless it carries `"save"` (the full Save first,
no switch if it fails), create copies the live state into the new profile
only, rename and delete leave them pending.

### Which profile a write lands in

An engine writes the profile it **runs**: the one the configuration its live
state was last seeded from names active — the file at a start, a live-handoff
sidecar it restored, the state it adopted on resuming from standby, a Reload,
a profile switch. It publishes that name as the active one of
`/state/profiles` (`RendererControl::running_profile`). The file can have
another profile active by then: a handoff restored over a file that was
switched or edited meanwhile. The profile the file has active, and that
profile's `render`, are the file's: a running engine changes them only when
that is the profile it runs.

- **Save** (`/control/save_config`, a switch sent with `"save"`) writes the
  whole live state into the running profile's section: `render` when the file
  has that profile active, its `profiles` entry otherwise. A running profile
  the file does not have is made, from what a new file starts from
  (`render.osc: true`) and nothing of the file's active profile. A file that
  does not exist (any more) has no active profile to leave alone: the write
  that makes it makes the running profile its active one.
- **The handoff sidecar** is the running profile's: it names that profile
  active and holds the live state over that profile's section, with the
  file's own active profile kept as a `profiles` entry, so the next instance
  runs, and saves, the same profile.
- **A targeted view write** (the cadences; a recenter, the `front` step of
  a calibration, which recenters, and a calibration's axes, written when
  `up` completes it or `reset` clears it: "a capture"; `left` writes
  nothing) goes to the running profile's section at once, or
  waits for the Save, marked unsaved. Which one depends on the file, as the
  two tables below say. This is the one statement of that rule; the rest of
  the documentation points here. A pending or cached handoff is amended
  only when it is the profile the file write resolved to: the running one,
  or, for a control no host seeded, the file's active one (none when the
  file does not load); never another profile's.

  "Has the running profile" means the file names it active (with or without
  a `render`: `active_profile: a` alone, or `{}` for the implicit default)
  or holds it in `profiles`. A `render` the write needs is made.

  Each table is generated: its test lays out every file state the code
  branches on (missing, in a directory that takes a file or refuses one;
  present and writable, in a writable or a read-only directory; present
  and read-only, in either; present and failing to parse, unreadable, or
  from a newer build) against every way the file can have the running
  profile, for a control seeded with the running profile and one not
  seeded, writes, and compares the outcome with the table. Rows that
  behave the same are merged only where the test shows they do. Each row
  is one write, and a calibration step makes at most one: the recenter on
  `front`, the axes on a completed `up` or on `reset`, nothing on `left`.
  The handoff of the profile the write resolved to (above) is amended
  whatever the row, a file that does not load included when a running
  profile is known; it never sets `saved`. A control no host seeded with
  a running profile runs the file's active one: the tables hold with
  that profile as the running one.

  **A cadence change** (`metering/rate_hz`, `diag/rate_hz`), checked by
  `a_cadence_write_follows_whether_the_file_has_the_running_profile`
  (`runtime_control::persist`):

  | The file | The file afterwards | `/state/config/saved` |
  |---|---|---|
  | does not exist (any more), its directory takes a file | made: the running profile active, holding that value alone (and what a new file starts from) | `0`: the rest of the running state is not in it; the Save writes it |
  | does not exist, its directory refuses a file | still does not exist | `0` |
  | has the running profile, the file writable (its directory either way: a save that cannot make its temporary file writes in place) | the value written | unchanged |
  | has the running profile, the file read-only | untouched | unchanged (the failure is only logged) |
  | does not have the running profile (only others), writable or not | untouched | `0`: the Save, which makes the profile, writes it |
  | does not load (fails to parse, cannot be read, a newer build wrote it) | untouched | unchanged (the failure is only logged) |

  The two "unchanged" rows over a write that did not happen are what the
  code does today, not a promise: `saved` can stay `1` with the new
  cadence nowhere on disk.

  **A capture**, checked by
  `a_capture_write_follows_the_running_profile_and_its_sensor` (a recenter
  and a calibration's axes, each row; turned 36° or neutral; with and
  without a frame held for the sensor). "Stores the sensor" means the file
  names, for the captured source, the sensor that supplied the capture:

  - OSC: `osc_address` when set (blank counts as unset; spaces around it
    are ignored), else `osc_sensor`; when both are set, `osc_address`
    decides, even if `osc_sensor` names the captured one. Neither: no OSC
    sensor.
  - Sony: `sony_port` as the port it reads as (a quoted number parsed, a
    fraction rounded, clamped to 1–65535; a value that is not a number
    counts as absent), else the default port (4243). A live port other
    than the default is not stored over a file without `sony_port`, nor
    over a file that does not exist.
  - Nx: always stored (it has one sensor).

  A file that does not exist, or has the running profile without
  `head_tracking`, names the default Sony port and Nx, never an OSC
  sensor. So does a file whose running profile is active with no
  `render` and keeps its keys only under `profiles` (only a hand edit
  makes one): those keys, and a frame held there, are not read. A write
  that lands in that profile starts from the defaults and replaces the
  entry, dropping what it held alone: a known defect, the same on `main`
  at f3ca5376, tracked for its own fix. What every other operation does
  with that entry is listed in `docs/config-profiles.md`.

  | The file | Turned capture | Neutral capture (identity) |
  |---|---|---|
  | does not load (fails to parse, cannot be read, a newer build wrote it) | untouched; `saved 0` | untouched; `saved 0` |
  | exists, does not have the running profile (only others), writable or not | untouched; `saved 0` | untouched; `saved 0`: the Save makes the profile, and writes the frame with it |
  | does not exist, or has the running profile, and does not store the sensor | untouched; `saved 0` | untouched; unchanged |
  | does not exist, stores the sensor, its directory takes a file | made, the capture in it; `saved 0`, as for a cadence | nothing to write; unchanged |
  | does not exist, stores the sensor, its directory refuses a file | still does not exist; `saved 0` | nothing to write; unchanged |
  | has the running profile, stores the sensor, and already holds the captured rotation (identity: none, or identity written out), writable or not | untouched; unchanged | untouched; unchanged |
  | has the running profile, stores the sensor, holds another rotation or none, the file writable (its directory either way) | written; unchanged | the frame cleared if it held one, else untouched; unchanged |
  | has the running profile, stores the sensor, holds another rotation or none, the file read-only | untouched; `saved 0` | untouched; `saved 0` when it would clear a held frame, else unchanged (nothing to write) |

  A rotation is the same in either quaternion sign (`[w,x,y,z]` and its
  negation, identity's two signs included) and short of normalisation
  rounding (under about 0.08°): a capture of the rotation the file holds
  changes nothing there, not even another sensor's empty entry, and leaves
  nothing unsaved. A capture that waits for the Save is written by it, with
  what names its sensor.
- **Profile operations** are about the running profile: switching to it is
  the no-op, the profile the file has active is a target like any other,
  create copies the live state over the running profile's section, a rename
  of the running profile keeps it running under the new name, and it cannot
  be deleted, and no other profile can be created under, or renamed to, its
  name, also where the file does not have it yet. Create, rename and delete
  leave the file's active profile where it is.

What a Save keeps is therefore the running profile's content, not which
profile the next start runs: a start reads the file's active profile, and a
running profile saved under `profiles:` is there to switch to. The same goes
for the machine-level input plumbing (`input_mode`, `input_pipe`,
`live_input`, the bridge paths): saved into a profile the file does not have
active, it is not what the next start reads, and a switch to that profile
carries the outgoing `render`'s over it (`docs/config-profiles.md`).

A control no host seeded (no profiles view set) runs no profile of its own:
its writes follow the file's active one. A write into the file's active
profile realigns its `profiles` mirror with its `render`, as before; what
other operations do with that mirror is listed in
`docs/config-profiles.md`.
`--save-config` is not a live write: it saves the configuration the command
line resolved, as the active profile of the file. The room scale it may
write next to a room in ratios (`render.room_scale_m`, the layout radius a
start plays that room at) is render / engine state like the room itself.
It is written only by `--save-config`, and replaced by the room in metres
only where a room is stored: `--save-config` again, or a write of the
whole live state (the Save, a save-and-switch, a profile created from the
live state; the handoff sidecar carries the same form). Profile copies and
renames carry it with the section.

A config read differently than it is written — one from before
`render.evaluation_grid`, migrated when the bridges load
(`docs/multi-bridge.md`) — is marked unsaved and left as it is on disk: the
Save records the migration.

Nothing writes the whole live state to `config.yaml` except the explicit Save.
A change only a restart can apply (a new bridge) uses `/control/restart`, which
carries the unsaved state over in the sidecar instead of saving it.

Every write starts from the file on disk (`Config::load_for_update`). A
`config.yaml` that fails to parse — the engine then runs on defaults and
publishes `config_status = parse_error` — is never written: the Save, a
profile operation and a targeted view write are all refused, and the Save
error says the file was left untouched. Fixing the file is not enough to save
again: until a Reload (a restart on the CLI) or a profile switch reads it back
into the live state, `config_status` stays `parse_error` and the Save is still
refused, since the live state it would write is those defaults. A live state
handed over to the next instance (a restart keeping it, mpv taking over)
carries that origin in the sidecar (`live_from_parse_error`), so the next
instance keeps `parse_error` too, whatever the file now holds.

Every save writes `schema_version` at the top of the file
(`CONFIG_SCHEMA_VERSION` in `renderer/src/config.rs`). A build that reads a
higher one than it knows runs on what it understands of the file, publishes
`config_status = newer_schema` and refuses every write to it, as for a
parse error. The version is bumped only when a build changes what an existing
key means, or moves or retires one. New keys and new enum values need no bump:
an older build keeps both through a save. A key it does not model lives in the
section's `extra`. An enum value it does not know does not fail the file: the
field falls back to its default with a warning, and the value is kept in
`extra` under its own key. A save then writes it back unless the field holds a
choice of this build's: a value other than the one the absent key stands for.
Files from builds older than the key carry no `schema_version`, and those
builds save their content under the newer number, so the key only protects
from the build that introduced it onwards.

A write that goes through replaces the file atomically (temp file, sync,
rename) and a Save or a profile operation keeps the previous one as
`config.yaml.bak`. A targeted view write and the handoff sidecar are written
the same way but without the `.bak` and without syncing the directory, so a
view change never rotates away the file as it was before the last Save. Where
the rename would fail or change what the file is — a directory that is not
writable, a file with other hard links or owned by another user or group — the
file is rewritten in place instead, as before (not atomic; the `.bak` is then
best-effort). A file without write permission (`chmod a-w`, an ACL) is
refused, as before, although the directory would allow the rename; a symlink
is written through even when its target does not exist yet, creating it.

### Studio (`omniphony-studio-egui`)

- **View** state lives in `crate::prefs::Prefs` and is written through the
  debounced `json_store::Writer`: a change marks the prefs dirty and the next
  frame submits them. `prefs::display` holds the Display panel's settings,
  `prefs::view` the rest of the view — camera (taken at rest), window size,
  position and maximised state, open sections, tabs, the speaker-test
  settings, the Advanced switch (Essentials view or the full board; a file
  from before the switch opens on the full board). Never persist through egui's memory (`ctx.memory`, `ctx.data`):
  it is not saved, and another toolkit would not have it (`ARCHITECTURE.md`);
  sections, whose open state egui animates, report every toggle back to
  `prefs::view` (`ui::section::take_changed_open_states`).
- A new field of the scene's `ViewSettings` or `VolumeSettings` does not
  compile until `prefs::display::every_display_setting_is_classified` names
  it as kept or not kept, with the reason.
- **App** state lives in `RuntimeConfig` (`osc_config.json`), written through
  the same kind of writer.
- **Render / engine** state is sent to the engine and nowhere else. Studio
  sends `/control/save_config` only from the Save button and the quit prompt,
  through `commands::engine::request_save_config` — and asks for a save before
  a profile switch only when the user picks *Save and switch*. No panel, no
  Apply, no profile change saves on the user's behalf.

### Leaving with unsaved edits

The footer's indicator is the engine's word on its file (`/state/config/saved`),
shown only while connected: a renderer that is gone has nothing to save. Where
unsaved edits would be dropped, Studio asks first — and only then:

- **Closing Studio** holds the close back (`guard_quit_request`, run from
  `App::logic` so it works behind a minimised window) and offers *Save and
  quit*, *Quit without saving* or *Cancel*. *Save and quit* closes once the
  engine confirms the save; a failure brings the prompt back with the reason.
  The prompt also says whether quitting stops the renderer (one Studio launched
  without keep-alive) or leaves it running with the edits.
- **Reload** asks before discarding them.
- **Switching profile** asks: *Save and switch*, *Switch without saving* or
  *Cancel*.

Limits: on macOS, Cmd+Q from the application menu terminates without a close
event, so only the window's close button is guarded; a Studio killed by a
signal asks nothing.

## Adding something

1. Say which class it is. When in doubt: *does it change a sample that reaches
   a speaker or the headphones, or what the engine does with one?* Then it is
   render / engine.
2. Wire it as its class says above. For a render / engine setting, add it to
   `store_live_into_config` (and the host's `amend_saved_config` for host
   fields) and seed it back at start, or the Save lights for nothing.
3. Name its class in the control's row of
   [`docs/osc-control-contract.md`](osc-control-contract.md) when it is not
   render / engine.

## How the rule is held

Written rules drift; these fail the build instead:

- `omniphony-renderer/runtime_control/tests/persistence_policy.rs` — every
  `PersistOp` (a write that bypasses Save) must be one of the view-state
  exceptions above, and only the Save handler, the profile operations and the
  shutdown handoff may call the whole-state writers.
- `persist::tests::running_profile` (in `runtime_control`) and the profile
  operation tests of `orender_engine` — with one profile running and another
  active in the file, the Save, the handoff, each `PersistOp` and each
  profile operation write the running profile and leave the other as it
  was.
- `live_options_conformance::every_option_dirties_on_a_change_and_only_then`
  — every registry option lights the Save button on a real change and never
  on a re-send of the current value.
- The native Studio's architecture test, rule `save-config` — only the Save
  button, the quit prompt and the profile-switch prompt save.
- `prefs::display::every_display_setting_is_classified` — a new display
  setting does not compile until it is classified.

When one of them fails, decide which class the new thing is; do not widen the
allow-list to get the change through. A genuine new exception is added here,
under *Exceptions, and why*, with its reason, in the same change.

## Known deviations

None. A change that has to leave one behind lists it here, with the reason.
