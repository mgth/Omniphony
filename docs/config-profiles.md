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
  file switched meanwhile, a file switched under a running engine), the
  engine's writes go to the profile it runs, under `profiles:`, and `render:`
  and `active_profile` stay the file's: see "Which profile a write lands in"
  in [persistence-policy.md](persistence-policy.md).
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
`bridge_path` / `bridge_paths`) and who may reach the engine (`osc`,
`osc_rx_port`, `osc_bind`, `remote_control_port`, `remote_control_bind`) are
carried over from the
outgoing render section instead of taken from the incoming profile. Profiles
describe the *output/listening* side; the input side and the listeners belong
to the machine. Output-side device fields stay
per-profile on purpose (a different speaker set is often a different DAC).

Fields that are only read at engine construction (input plumbing, output
backend/device, VBAP grid sizes) still land in `render:` on switch and take
effect at the next engine start, consistent with the existing
restart-required behaviour elsewhere.

## Switching semantics

`switch(new_name)` on the control thread. Switching to the running profile
is a strict no-op (state re-broadcast only), and the target profile is
preflighted first, read as the switch reads it (a room in metres replaces
its ratio keys): a profile whose `speaker_layout` file no longer loads, or
whose render settings a build refuses (a `room_ratio` that overflows or does
not parse, an unknown distance model: `renderer_build::check_render_config`;
a number out of its range is brought within it instead, as at a start),
refuses the switch outright, before anything is saved or committed, instead
of half-applying its parameters on the previous layout. A reload in place (an embedded host,
which cannot restart) and a standby resume check the render settings of the
section they read the same way: on one that would not run they change
nothing (the engine keeps the profile it runs, its live state and its save
flag) and say why on `/state/config/save_error`
(`docs/persistence-policy.md`). The CLI reloads by restarting on the file,
which a start checks as it always has: one it cannot start on ends the run.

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
   `editable_layout` (a profile without one keeps the running layout), at
   the radius the profile's room stores: half its width in metres, or its
   `room_scale_m` next to a room kept in ratios
   (`RenderConfig::fit_layout_to_room`). Then bump the geometry generation
   and run the existing
   background recompute (`catch_unwind`, `recompute_error` broadcast on
   failure — a broken profile shows the standard Studio error banner and the
   audio keeps playing on the previous topology).
5. **Publish**: the new topology lands via the `ArcSwap` swap; the audio
   thread picks it up at the next frame boundary, band engines and cascade
   geometry refresh off the topology-identity check. No crossfade — a layout
   change is discontinuous by nature, exactly like today's layout edits.

**Stand-in layout.** A start reads the host's own layout file if it has one
(the command line passes the section's `speaker_layout` link as that file),
else the section as a switch reads it: its embedded layout, else its link,
else 7.1.4. A command-line start refuses a layout file that does not load.
The embedded host (mpv), which passes no file of its own, comes up on 7.1.4
when the section's link does not load, rather than not at all; the
decoder-less runtime (`orender_engine::degraded`), which exists to report an
error, does the same for any file that does not load. That 7.1.4, shown for a file that did not
load over a section that embeds no layout, is a stand-in, not configuration
(`renderer::live_params::SubstituteLayout`); the section's own layout playing
instead is that section's, saved as ever. While a stand-in is in use, a Save,
a save-and-switch, a profile created from the live state and the handoff to
the next instance write the section's `speaker_layout` link as the runtime
found it and no embedded layout, never the stand-in. The room is still
written. Where the section stores a room scale, the stand-in plays at it, the
room goes in metres, and the linked layout is fitted to it when it loads
(step 4 above), so a room resized on the stand-in carries over. A section
that stores no scale keeps none: its room goes in ratio keys alone, and the
linked layout plays at its own radius, not the stand-in's. A room the user
changed in metres while the stand-in played (its radius, or a depth, height,
rear or lower extent) is theirs, though the stand-in is not: it goes in
metres, and the linked layout is fitted to it once it loads; a handoff of
that state carries it to the next instance, whose Save keeps it. A commit of
the Studio's room form that leaves every extent as it was is no change.

It ends when a configured layout loads (a switch to a profile with a layout of
its own, the next start) or when the user makes the layout shown theirs:
another layout put in its place, a speaker added, removed, moved or changed,
a speaker's delay, trim or correction filter changed, speakers calibrated or
filters applied by a measurement client. From then on it is saved like any
layout. The room's size and a mute do not end it. A reload or a resume whose
link does not load keeps the layout playing as a stand-in for that link.
Where the host's own layout file did not load, a profile without a layout of
its own is on a stand-in for as long as that runtime lives.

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
| `/omniphony/state/profiles`          | `s json`       | broadcast `{"active": …, "names": […], "generation": …, "instance_epoch": …}` (the last two: `/control/guard`, `docs/osc-control-contract.md`) |

Names are trimmed, non-empty, unique and at most 64 bytes of UTF-8
(`renderer::config::PROFILE_NAME_MAX_BYTES`; a longer name already in the file
is left alone, only a new one is refused, on `/state/config/save_error`);
create refuses an existing name, rename refuses a colliding target. Every mutation writes the profile list and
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
`create`, and `switch` once the state shows the profile; Delete switches to
another profile, then sends `delete` once the state shows that one active
(`core/src/host/services/profile_steps.rs`). All labels through i18n,
8-locale parity gated by the Studio core's i18n tests
(`cargo test -p omniphony-studio-core i18n`, from `omniphony-studio-egui/`).
