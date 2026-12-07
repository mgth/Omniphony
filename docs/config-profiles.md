# Named configuration profiles

Status: accepted — implemented behind this document.

Users listen to the same machine through different setups: a speaker array in
the living room, headphones at the desk, a second listening position with its
own delays and gains. Today switching between those means hand-editing
`config.yaml` or re-doing a dozen Studio tweaks. A *profile* names one complete
listening setup — speaker layout, render options, output mode (speaker /
binaural direct / binaural cascaded), backend and its parameters, gains — and
the stack can switch between profiles live, from Studio or over OSC.

This is phase C of the speaker-stage roadmap; it builds on the
SpeakerRenderStage extraction (#222), the cascaded binaural mode (#223), the
Studio output-mode combo (#224) and the live options registry
([live-options-registry.md](live-options-registry.md), #180–#182).

## Config schema

Two new **typed, top-level** keys in `config.yaml`:

```yaml
global: { … }

render:            # ← unchanged: the ACTIVE profile's content, authoritative
  current_layout: { … }
  render_backend: vbap
  binaural: { output_mode: speaker, … }
  …

active_profile: speakers

profiles:          # name → full render section (same schema as `render:`)
  speakers:
    current_layout: { … }
    …
  headphones:
    binaural: { output_mode: binaural, mode: cascaded }
    …
```

Design rules:

- **`render:` stays the single source the engine loads.** `Engine::from_paths`,
  the CLI bootstrap, the targeted option persist, `persist::save_live_config`
  and the `config.live.yaml` sidecar all keep operating on `config.render`
  exactly as before. That section *is* the active profile. Live OSC tweaks
  therefore persist into the active profile with **zero changes** to the
  existing persistence machinery — as long as the profile the engine runs is
  the one the file has active. When it is not (a live handoff restored over a
  file switched meanwhile), the engine's writes go to the profile it runs,
  under `profiles:`, and `render:` and `active_profile` stay the file's: see
  "Which profile a write lands in" in
  [persistence-policy.md](persistence-policy.md).
- **`profiles:` mirrors every profile by name**, including the active one.
  `Config::save()` upserts `profiles[active_profile] = render` before
  serialising, so the mirror can never be more current than `render:` when
  written by a binary that knows about profiles.
- **Load rule:** the effective render config is `render:`, always. If a
  hand-edited file makes `profiles[active_profile]` differ from `render:`,
  `render:` wins for the running engine and the mirror is realigned on the
  next save. To activate a different profile by hand, edit `active_profile`
  *and* let the engine switch (or copy the section); the OSC/Studio switch is
  the supported path.
- Each profile entry is a full `RenderConfig`, so unknown keys inside a
  profile ride the existing `#[serde(flatten)] extra` convention and
  round-trip untouched. The two new top-level keys are typed on `Config`;
  older binaries park them in `Config::extra` and preserve them verbatim.

### Migration

Lazy, on first save by a profiles-aware binary: if `active_profile` is absent
it becomes `"default"` and `profiles.default` is written as a mirror of
`render:`. A flat legacy file is therefore valid as-is (implicitly one
"default" profile) and is only rewritten when something saves — no load-time
file mutation, no flag day. Older binaries keep reading `render:` and their
saves keep the new keys through `extra`.

### What a profile covers

Everything in `render:` — with one carve-out at **switch time**: the
machine-level input plumbing (`input_mode`, `input_pipe`, `live_input`,
`bridge_path` / `bridge_paths`) is carried over from the outgoing render section instead of
taken from the incoming profile. Profiles describe the *output/listening*
side; the input side belongs to the machine. Output-side device fields stay
per-profile on purpose (a different speaker set is often a different DAC).

Fields that are only read at engine construction (input plumbing, output
backend/device, VBAP grid sizes) still land in `render:` on switch and take
effect at the next engine start, consistent with the existing
restart-required behaviour elsewhere.

## Switching semantics

`switch(new_name)` on the control thread. Switching to the already-active
name is a strict no-op (state re-broadcast only), and the target profile is
preflighted first: a profile whose `speaker_layout` file no longer loads
and that embeds no layout to stand in for it (see "Speaker layout" below), or
whose render options a live re-seed refuses (a malformed room or distance
model), refuses the switch outright, before anything is written or
published (the Save of a save-and-switch included), instead of
half-applying its parameters. The target is checked as the switch installs
it, its room in metres derived into its layout and ratios. A target the
file does not have is refused the same way. A reload in place and
a standby resume check the state they apply the same way: one the engine
cannot run changes nothing.

**Speaker layout.** One rule chooses the layout a profile plays on, on every path that installs
one (`orender_engine::layout_choice`). The sources are:

- the host's explicit layout: the mpv layout option, the CLI's
  `--speaker-layout` flag (not the file a profile links, which the CLI
  reads through the same argument);
- the profile's own layout: the file its `speaker_layout` links, else the
  one it embeds (`current_layout`). A section with both plays the link, as
  a CLI start always has; a link that no longer loads is logged and the
  embedded layout plays instead. With no embedded layout to stand in, a
  link that no longer loads refuses a switch or a reload (nothing changes)
  and fails an engine start. A layout without a speaker (an embedded one,
  which is not checked as it loads) is refused the same way, never played:
  an embedded layout does not stand in for a link unless it has one. A mono
  or stereo layout (one or two speakers, which a client can apply and save)
  plays like any other, although a layout *file* needs three to load. No
  write keeps a layout without a speaker: the layout edits over OSC refuse
  to empty it, a Save, a save-and-switch, a Create and the handoff keep the
  section's layout instead, and a CLI save over one is refused;
- 7.1.4.

| Path | Order |
|---|---|
| Engine start (CLI, mpv / liborender, decoder-less fallback), reload in place, standby resume | host, profile's own, 7.1.4 |
| Profile switch | profile's own, host, 7.1.4 |

So the host's explicit layout wins at a start and at a reload; a switch
takes the target's own layout, and the host's only stands in for a target
without one. A reload after a switch is a reload: the host's layout wins
again, and so does a standby resume, which re-reads the handed-over state
as a start would. Never the layout of the profile left. Whichever layout is chosen
gets the radius the profile's room in metres stands for. The host's layout
file is read again each time it is chosen (a reload, a switch, a resume), as
a start would read it now; when it no longer loads, the layout last read
from it plays.

A profile plays as an engine starting on it would otherwise, whichever way
it comes to run: the file's active profile named without a `render:` is
the defaults. A `profiles` entry it has (only a hand edit makes one: no
writer leaves the active profile without a `render` next to its entry) is
not what it plays. One rule decides what happens to that entry, whichever
profile runs: an operation that takes the file's active profile out of
`render`, or writes into it, replaces the entry; every other operation
leaves it as stored, unknown keys included, and makes no `render`. Checked over such a file, one test
per operation (`orender_engine/src/osc/profiles.rs`, from
`a_rename_of_another_profile_keeps_the_active_profiles_entry` on):

| Operation | The entry afterwards | On `main` (f3ca5376) |
|---|---|---|
| create; delete or rename of another profile | as stored, no `render` made | the same |
| a view write into another running profile | as stored | (main wrote into the file's active profile) |
| switch away from it | the defaults (an empty section), not the stale entry | kept as stored |
| rename of it | the defaults, under the new name | moved as stored |
| the Save, alone or before a switch | the running state, written into it | the same |
| a view write or capture into it | started from the defaults, the entry realigned: a known defect | the same |
| `--save-config` running it | the state the command line resolved | the same |
| `--save-config` running another profile (a handoff of it restored) | the defaults | the entry the handoff carried, whatever the file held |

Switch away and rename of it differ from `main` on purpose (asked for on
#914): a profile taken out of `render` keeps what it played, not a mirror
it never ran, also while another profile runs. So does `--save-config`
over a restored handoff of another profile: on `main` it wrote that
profile active and copied the file's active profile from the handoff's
copy (probed with the `orender` binary of f3ca5376: `profiles.a` took the
handoff's keys and lost the file's); here the file's active profile keeps
what it ran: its `render` in the file, or the defaults without one. A view write while the engine runs a restored handoff
of another profile wrote into the file's active profile on `main`; here
it lands in the running profile.

Every profile operation (create, rename, delete, switch), accepted or
refused, malformed included, first checks that the running profile is
durably on disk: the file exists, parses, and has an entry for it. When it
does not (the file deleted, replaced by one holding only other profiles,
or no longer parsing), the running state is unsaved (`/state/config/saved
0`) and the shutdown hands it over. A switch that goes through then runs
its target as the file says, saved; a rename of the running profile the
file did not have leaves it unsaved under its new name. A file a newer
build wrote is read for this like any other: holding the running profile,
it keeps it saved. A live state that is only the built-in defaults (a start, reload or
adoption on a missing or broken file, nothing restored or edited since)
has nothing of the user's to keep, so this check leaves it saved: a
handoff of it would hide the file installed or repaired before the next
start (`a_start_on_built_in_defaults_has_nothing_to_hand_over`). A
create, or a rename of the running profile, that writes the missing file
still marks it unsaved. Tested over every operation and each of those file
states (`no_profile_operation_leaves_saved_while_the_running_profile_is_off_disk`,
`orender_engine/src/osc/profiles.rs`). The check is about an entry, not
its content: a file replaced by one whose entry for the running profile
holds something else still counts. It runs when a profile operation
arrives, not when the file changes: a file deleted with no operation after
it is found by the next Save or profile operation. A reload, and the
adoption of a handoff at a standby resume, are not profile operations:
they replace what runs with the file's state (the defaults for a missing
or unparsable file, as a start on it would), which is then saved by
definition, and handing those defaults over would replace the user's
unsaved state at the next start.

1. **Unsaved edits** of the outgoing profile are discarded: a profile
   operation never saves behind the user's back
   (`docs/persistence-policy.md`). A client that wants them kept sends
   `[new_name, "save"]`: the engine runs the full Save (host fields included,
   into the outgoing profile) first and refuses the switch if it fails.
   Studio asks which the user wants before switching with unsaved edits.
2. **Swap**: `render = profiles[new_name]` (with the input-plumbing carve-over),
   `active_profile = new_name`, `Config::save()`, delete the sidecar and clear
   the overlay cache (a deliberate state change supersedes any pending
   handoff).
3. **Re-seed** the live params from the new render section through the same
   seeding functions the construction path uses (see parity below) —
   preceded by a reset of every profile-covered live field to its default.
   The reset matters: the persist layer stores defaults as *absent* keys and
   the shared seeds only assign pinned values, so without it the outgoing
   profile's values (backend, evaluation mode, registry options, backend
   param bag) would leak into the incoming profile and be committed into it
   by the next save. A profile switch always requests a rebuild because the
   layout may have changed; if one is already running, the request is queued
   and re-triggered when it finishes rather than dropped.
4. **Stage + rebuild**: install the new profile's layout in
   `editable_layout`, bump the geometry generation and run the existing
   background recompute (`catch_unwind`, `recompute_error` broadcast on
   failure — a broken profile shows the standard Studio error banner and the
   audio keeps playing on the previous topology).
5. **Publish**: the new topology lands via the `ArcSwap` swap; the audio
   thread picks it up at the next frame boundary, band engines and cascade
   geometry refresh off the topology-identity check. No crossfade — a layout
   change is discontinuous by nature, exactly like today's layout edits.

Cheap live fields (output mode, binaural mode, gains) apply immediately in
step 3; the topology follows a few tens of milliseconds later. The transient
window is harmless: cascaded binaural re-derives its geometry when the new
topology publishes.

Failure modes: unknown profile name → error log + state re-broadcast, no
change. Rebuild failure → live params already reflect the new profile, the
error banner points at what to fix, the previous topology keeps rendering.

## Profile operations and OSC surface

Primitive operations, composed by Studio:

| Address                              | Args           | Effect |
|--------------------------------------|----------------|--------|
| `/omniphony/control/profile/switch`  | `s name`, `s "save"`? | switch as above |
| `/omniphony/control/profile/create`  | `s name`       | live state → `profiles[name]` (no switch; the active profile's file untouched) |
| `/omniphony/control/profile/delete`  | `s name`       | remove; refused for the active profile (the one the engine runs, and the one the file has active) |
| `/omniphony/control/profile/rename`  | `s old, s new` | rename key; follows `active_profile` if it was active |
| `/omniphony/state/profiles`          | `s json`       | broadcast `{"active": …, "names": […]}` |

Names are trimmed, non-empty, unique; create refuses an existing name,
rename refuses a colliding target. Every mutation writes the profile list and
re-broadcasts the profiles state (unsaved edits stay pending, except across a
switch); the state also rides the periodic snapshot.

**Why not a registry `OptionSpec` row?** The registry models scalar fields of
`LiveParams` with pure `set`/`config_store` functions; a profile switch is a
whole-config transaction with file I/O, layout staging and a forced rebuild.
It follows the registry's *conventions* (contract constants in
`osc_contract::ALL_CONTROL`, snapshot block, conformance test) without
pretending to be an option.

## FFI/CLI parity

The config→control seeding half of `build_spatial_renderer` (backend id and
params, evaluation mode, hybrid, distance metrics, binaural block, plus the
registry seed and the ramp/DRC/meter-rate seeds currently duplicated in
`Engine::from_paths` and the CLI bootstrap) is extracted into
`seed_control_from_render_config(control, render_cfg)`. Construction (both
hosts go through `build_spatial_renderer`) and the live switch call the same
function, so a profile activated at boot and the same profile activated live
cannot drift. `RendererControl` gains a small `profiles` info block (active
name + name list) seeded at boot by both hosts and updated by the ops above;
`Engine::from_paths` remains the FFI anchor per the existing parity rule.

## Studio

A compact always-visible row at the top of the left overlay (above the
accordion sections, so expanding it never resizes the 3D viewport): a
profile picker plus create / rename / delete icon buttons
(`omniphony-studio-egui/src/panels/profiles.rs`). The picker follows the
output-mode combo pattern: change → core command
(`core/src/host/commands/profiles.rs`) → OSC, with the row re-populated from
the state echo, never trusted locally. `core/src/model/app_state.rs` mirrors
`{activeProfile, profileNames}` (camelCase renames), fed from
`/omniphony/state/profiles`. Create prompts for a name, then sends
`create` + `switch`. All labels through i18n, 8-locale parity gated by
`node omniphony-studio-egui/scripts/check-i18n.mjs --strict`.
