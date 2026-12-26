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
| **View** | How Studio (or the mpv overlay) shows things: layout, camera, toggles, colours, plots, tabs, test-tool settings (the object injection's, the static-object hold), monitoring cadences | Studio: `studio-egui-prefs.json`. Engine: `config.yaml` for the cadences, `overlay-prefs.conf` for the overlay | At once (Studio debounces 600 ms) | Never lights it |
| **App** | How Studio reaches and launches the engine: host, ports, auto-start, keep-alive, last folders, which engines were paired (`paired_targets`) | `osc_config.json` | At once (200 ms debounce) | Never lights it |
| **Render / engine** | Anything that changes what is heard or how the engine behaves: backend, layout, gains, delays, room correction filters, binaural, placement, input, output, latency, options, profiles | `config.yaml` | **Only** on `/control/save_config` | Lights it on a real change |
| **Action** | A button that writes a file it names: layout export, backend script save, SOFA upload, installing the service | The file the action names | On the click | Never lights it |
| **Transient** | Gestures and live-only state: mutes, the source bounds box, muting the static objects, a manual head pose, test signals, subscriptions, resets, selections, open modals | Nowhere | Never | Never lights it |

### Exceptions, and why

An exception needs a reason stronger than convenience. These are the ones that
stand:

- **Head-tracker recenter and calibration** are written to `config.yaml` at
  once, as view state. They measure where the sensor sits on the listener's
  head, not a choice about the mix: a Save prompt after every recenter would be
  noise, and losing a calibration to a crash would be a chore.
- **Monitoring cadences** (`metering/rate_hz`, `diag/rate_hz`) live in
  `config.yaml` because the CLI and the embedded engine both start from them,
  but they only shape what clients display, so they are view state.
- **The live-handoff sidecar** (`config.live.yaml`) carries the *unsaved*
  render state across an engine handoff (mpv track change, standby renderer
  resuming, a `/control/restart`) for up to ten minutes. It never touches
  `config.yaml`, and what it restores comes back unsaved. It is a relay, not a
  save. A host with nothing unsaved writes one only to carry which profile it
  runs, when the file has another active (below); that one is marked
  `live_saved` and its state comes back saved. The engine that gives its OSC
  port up writes it before the port is released, once, with everything its
  listener accepted until then: whoever takes the port reads it and owns the
  live state from there, so the previous owner does not write it again when it
  is torn down later (a track change creates the new engine before it destroys
  the old one), nor when it stands by again or is torn down while standing by.
  An engine that never held the port (another kept it and would not yield,
  and it runs on without a listener) hands nothing over: the port's holder
  owns the live state, and this engine's teardown does not replace its
  handoff.
  That early write is for a successor that asks for the same port; one that
  binds another port, or reads its configuration before it binds, gets the
  write the departing engine makes at its teardown. A successor that could not
  wait that long reads without the handoff, and the late sidecar is consumed
  by a later read (whether to drop or adopt it instead: #1098). The listener
  settings (`osc`, `osc_rx_port`, `osc_bind`, `remote_control_port`,
  `remote_control_bind`) are not relayed: they are the machine's and always
  come from `config.yaml`, as across a profile switch, so an edit to them
  (closing remote control, moving a port) takes effect at the first restart.
- **A config file created by a write records `render.osc: true`.** With no
  config file, the engine embedded in a player runs with OSC on, so Studio can
  find it; a file without the key means off. Every write starts from
  `Config::load_for_update`, which, when the file does not exist yet, starts
  from that state, so whatever creates the file (the first Save, a view write,
  a profile operation) does not switch OSC off behind the user's back. It
  writes down what the engine already does, and never amends a file that
  exists.
- **The authenticated listener's own files** (`docs/remote-control.md`):
  `remote-identity.pem`, made once when the listener first starts, and
  `remote-clients.json`, written by a pairing and by a revocation. They hold
  credentials (the engine's key, hashes of the clients' tokens), not render
  state: a pairing that waited for Save would leave a client with a token the
  engine forgets at the next restart. Neither is `config.yaml`, and Save
  never writes them. The listener itself (`render.remote_control_port`,
  `render.remote_control_bind`) is set by hand in `config.yaml`: no control
  writes those two keys.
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
  that one field at once, leaves the config clean. The targeted write amends a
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

The room scale (`render.room_scale_m`, metres per ratio unit: the layout
radius a room kept in ratios plays at) is render / engine state like the
room itself. `--save-config` writes it next to a room it keeps in ratio
keys (a `--room-ratio` width other than 1, which the metres cannot hold), at
the scale the file's room had. Every write of the whole live state (the Save,
a save-and-switch, a profile created from the live state, the handoff
sidecar) stores the room in metres instead, whose width is the scale, and
drops the key, unless the next load would not read that room back: a load
takes the width as the reference, so it multiplies the scale by the width
ratio and divides every other ratio by it, and when the scale would leave
1 cm–1 km or a ratio 0.01–100 (a room 0.5 wide and 60 long, say), the room
is written in its ratio keys next to `room_scale_m` at the layout radius
instead, and reloads as it was. Profile copies and renames carry the key
with the section.
Whichever layout a section plays on is fitted to the scale it stores, in
metres or in the key: the one it embeds or links, the host's, the 7.1.4
default (also in place of a link that does not load) at engine start and in
the decoder-less runtime, and the profile's layout, linked or embedded, or
the running one it keeps (also in place of a link that does not load, on a
reload and a standby resume), on a profile switch, a reload and a standby
resume.
Every value is read bounded, so no save writes a room that is not finite:
the scale lies between 1 cm and 1 km (half a width that is infinite or not a
number is ignored, one of 0 or below is raised to 1 cm; a `room_scale_m` that
is no length or not above 0 is ignored, so the layout keeps its own radius),
an extent in metres that is no length reads as absent and one beyond 100 km
is lowered to it, and every room ratio lies within the bounds the room
options take (0.01 to 100; a `room_ratio` part that is no number makes the
config malformed, as any other malformed ratio: a start on it is refused,
and so are a profile switch, a reload in place and a standby resume,
before they change anything (the engine keeps the profile it runs, its live
state and its save flag, below); a rear, lower or centre blend that is no number reads as
absent). The live writers store the room, in metres rounded to the
micrometre or in ratios, against the layout radius brought within the same
bounds (a section without a scale on a layout wider than 1 km reloads at
1 km). `--save-config` drops a room length, scale, rear, lower or centre
blend the file held that is no number, and refuses to write a room the run
cannot play (a malformed `room_ratio`, whatever flags come with it, unless a
`--room-ratio` replaces it), leaving the file as it was.

### Which profile a write lands in

An engine writes the profile it **runs**: the one the configuration its live
state was last seeded from names active — the file at a start, a live-handoff
sidecar it restored, the state it adopted on resuming from standby, a Reload,
a profile switch. It publishes that name as the active one of
`/state/profiles` (`RendererControl::running_profile`). The file can have
another profile active by then: a handoff restored over a file that was
switched meanwhile, or a file switched under a running engine by another
instance. The profile the file has active, and that profile's `render`, are
the file's: a running engine changes them only when that is the profile it
runs, or by a profile operation that names them.

- **Save** (`/control/save_config`, a switch sent with `"save"`) writes the
  whole live state into the running profile's section: `render` when the file
  has that profile active, its `profiles` entry otherwise. A running profile
  the file does not have is made, from what a new file starts from
  (`render.osc: true`) and nothing of the file's active profile. A file that
  does not exist (any more) has no active profile to leave alone: the write
  that makes it makes the running profile its active one.
- **The handoff sidecar** (at quit, on yielding to another instance, on
  `/control/restart`) is the running profile's: it names that profile active
  and holds the live state over that profile's section, with the file's own
  active profile kept as a `profiles` entry, so the next instance runs, and
  saves, the same profile. A host with nothing unsaved hands over too when it
  runs another profile than the file's active one (`persist::live_handoff_wanted`),
  as after a Save of that profile: the sidecar is marked `live_saved` and the
  next instance runs the profile clean. A sidecar carries one profile's
  state and which profile ran, not a copy of the file: it is restored over
  the file as it is then, with that profile running (its handed-over state
  when unsaved, the file's section when clean), so what the user changed in
  the file since (another profile edited or added) is kept, by the next start
  and by its `--save-config` alike. A running profile the file no longer
  holds (or a file gone) is handed over, and restored, unsaved, since the
  sidecar is all that has it, also when the profile went missing after the
  sidecar was written; with the file gone, that profile is all that is
  restored, the file's other profiles and keys having gone with it. Over a
  file that fails to parse, the sidecar is taken
  as it was written (that file is refused until a Reload anyway). A file removed under a host that ran on it
  is handed over too, whatever profile it ran, by a host that still holds
  its port (one standing by handed over as it yielded, above); a host that started without a
  file hands over only what is unsaved, until a Save makes the file. A host with nothing to hand over drops the overlay it
  consumed, so a successor in the same process reads the file (unless the
  file fails to parse: the overlay is then the last state that ran, and a
  successor in the process runs it until a Save or a Reload, even once the
  file is fixed). Past the sidecar's ten minutes, a
  start reads the file's active profile again. The machine's input mode and
  live input are the file's active section's, carried over as a switch
  carries them; the pipe and bridge paths are the ones the host recorded. `--save-config` consuming such a handoff saves
  that profile, as the file's active one: the command line saves the
  configuration it resolved.
- **A targeted view write** (recenter, calibration, the cadences) goes to the
  running profile's section, and never makes one: where the file has no such
  profile, the value stays in the live state, which is marked unsaved, and
  the Save writes it; so does a write that fails, and a file that does not
  load (one being edited, one that cannot be read, one a newer build wrote),
  which is left untouched: the value is unsaved until a Save writes it once
  the file loads again, which a newer build's file never does in this one,
  and is handed over as the host leaves, its section then taking the place
  of the one in the file (a hand edit finished meanwhile included) at the
  next start. A state that is the defaults of a file that failed to parse
  when it was loaded is left as it is instead: no Save writes over it (see
  below). One that remakes a file removed under the host, as a
  profile operation's bookkeeping can, stores only part of the running
  state: the rest is then unsaved, and handed over as the host leaves the
  port. A pending
  sidecar is amended only when it is that
  profile's: another profile's is not written at all, nor is one past its
  ten minutes, so its age, which decides whether it is still restored, stays
  its own.
- **Profile operations** are about the running profile: switching to it is
  the no-op, the profile the file has active is a target like any other,
  create copies the live state over the running profile's section (over the
  file's active section while the file lacks the running profile), a rename
  of the running profile keeps it running under the new name, and it cannot
  be deleted, nor can another profile be created under, or renamed to, its
  name, also where the file does not have it yet.

What a Save keeps is therefore the running profile's content, not which
profile the next start runs: a start reads the file's active profile, and a
running profile saved under `profiles:` is there to switch to. The
machine-level input plumbing (`input_mode`, `input_pipe`, `live_input`, the
bridge paths) is the machine's, not a profile's: a start, a reload and a
switch read it from the file's `render` (`docs/config-profiles.md`), so a
Save of a running profile the file does not have active writes it there too,
the active profile's content otherwise left alone: the input pipe and the
bridge paths always, the input mode and the live input's node, description
and carrier channels when the saving host owns them (the command line's
does, the embedded one has none and leaves the file's). An input mode only a
newer build knows, kept in the file's active section, stays there unless the
saving host chose another mode, as every save keeps it.

### The config of a gain table file

A renderer told to (`render.vbap_table_config`, or `--vbap-table-config`) runs
on the rendering settings its gain table file carries (`render.vbap_table`,
`docs/from-file-evaluator-architecture.md`): the speaker layout, the room, the
crossover, the distance model, the backend and its parameters, and the
evaluation grid. They are not the device's, so nothing writes them into its
config: a start on them is not unsaved, and a Save leaves the section's own keys
as they are.

What is changed from there is the device's. A Save, and the handoff sidecar,
compare the live state with what it was when the renderer had just started, one
group of settings at a time (`layout`, `room`, `crossover`, `distance`,
`backend`, `grid`: the keys of a group only mean something together). A group
that differs is written whole in `render.vbap_table_config_changes`, beside the
section's own keys and never over them: without the file, the device runs on what
it had. It wins over the file at the next start, until it is brought back to what
the file asks for. The changes name the config they were made to; on another
file's they are left unused, and kept until a change to that one replaces them.

What one host hands over and the next does not play is kept, and saved with the
rest: an unsaved edit of the device's own settings through a host on the file,
the changes made to the file through a host that is not on it.

The two keys are the profile's, like the rest of its section: a switch to a
profile without them runs that profile on its own settings, and a Save there
writes them whole. Given as flags they are not saved, and hold until a switch or
a reload in place, a resume from standby included. A profile created from the
live state names the file, whatever asked for it, and has what other flags put
over it, so it plays what was heard; made while the file cannot be used, it does
not ask for it. `--save-config` writes the flags, and nothing of the file; it
warns of those the file will win over. On the command line a restart and a Reload
begin again with the flags, whichever profile runs.

The correction filters are the device's, by speaker name: one measured while the
file plays is saved in the device's own layout, and with the changed layout for a
speaker the device's does not have. A section without a layout that no longer
runs on the file goes to the built-in one, as a start would: the file's is not
kept playing, nor saved. A layout the host was given plays on.

A control no host seeded (no profiles view set) runs no profile of its own:
its writes follow the file's active one. A file that names its active profile
without a `render:` section is read, at every load, as that profile's
`profiles` entry in `render`: a start, a reload, a handoff and the command
line all run and write that entry. A file with no section at all for its
active profile (global keys alone) runs it on the built-in defaults, a resume
from standby and a Reload included, as a start does, except for the layout:
like a section that names none, it keeps the running one. The defaults a
missing or broken file falls back to change no running setting on a resume or
a Reload; the next start runs that fallback.

A section that would not run (a layout file that does not load, for a switch;
a room or a distance model a build refuses, for a switch, a resume from
standby and a Reload) changes nothing: the switch, the adoption or the reload
is refused, the engine keeps the profile it runs, its live state and its save
flag. A handoff a resume refuses is dropped: not adopted, not written back
(this process's next Reload or restart would read it), and not kept as this
process's overlay either. A host that started without a file is no longer on the
defaults of a missing one (`config_status`) once a write makes the file: a
Save, a view write or a profile operation. Any write realigns the `profiles`
mirror of the file's active profile with its `render`, as before.

A layout shown in place of one that did not load (a stand-in,
`docs/config-profiles.md`: at a start, embedded or decoder-less, or at a
reload or resume whose link fails) is never written as the section's: a
Save, a save-and-switch, a profile created from the live state and the
handoff write the section's layout link instead, until the user edits the
layout shown. Its radius is not written as the room scale either: where the
section stores a scale the stand-in was fitted to it, and the room is
written in metres as for any layout; a section that stores none keeps none,
its room written in ratio keys alone, so the linked layout plays at its own
radius once it loads, unless the user changed the room in metres meanwhile
(its radius, or any extent at the same width): that size is theirs, written
in metres, and the linked layout is fitted to it. Which applies is decided
from the section the stand-in took the stage for, and the room it then
played, not from the file at save time. A room brought back to exactly the metres it
played at then is taken as left as it was.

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
The backend names (`render_backend` and the two hybrid legs) follow the same
rule when the build has no backend of that name.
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
- `persist::tests::running_profile` (in `runtime_control`) and
  `osc::profiles::tests::running_profile` (in `orender_engine`) — with one
  profile running and another active in the file, the Save, the handoff,
  each `PersistOp` and each profile operation write the running profile and
  leave the other as it was.
- `osc::file_config_tests` (in `orender_engine`): on the config of a gain table
  file, what a Save, a handoff, a profile switch, a reload and a created profile
  write. A new config key does not compile until it is listed as carried by a
  file or as the device's own (`renderer/src/gain_tables/file_config.rs`).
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
