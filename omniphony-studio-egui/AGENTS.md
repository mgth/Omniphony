# omniphony-studio-egui: rules for coding agents

The Studio must stay replaceable by another UI toolkit, the way the web
frontend was replaced by egui. [`ARCHITECTURE.md`](ARCHITECTURE.md) states the
boundary and gives a recipe for each kind of change;
[`CONTRIBUTING.md`](CONTRIBUTING.md) has the build and test commands. Read
both before a first change. The short version:

- **Panels draw, and nothing else.** UI code (this crate: `app.rs`, `main.rs`,
  `panels/`, `prefs/`, `ui/`) never writes an `/omniphony/…` address, never
  calls `ctl.send*` or `control.send`, never assigns into the model or host
  state (`SharedState::read()` gives a read-only handle and there is no other
  way in), never spawns a thread or process, sleeps, or does file or network
  I/O, and never checks a deadline inside draw code.
- **A new control** is a typed function in `core/src/host/commands/` that
  clamps, applies the optimistic value and sends. The panel calls it with
  `&self.host`. Look for an existing one first: some of those ported from the
  previous host are still unused, so check that the one you reuse sends what
  the panel needs. A new address is declared in the shared `osc-contract`
  crate, not spelled in the Studio.
- **Periodic behaviour** is a service in `core/src/host/services/` with
  `tick(&mut self, state, now) -> Tick`, run on the core's own clock. It is
  never a `maintain_*` function in `panels/`.
- **The core** is the crate `core/` (`omniphony-studio-core`). Never add a UI
  crate to its `Cargo.toml`: egui, eframe, wgpu, winit, accesskit and rfd are
  all out, and CI checks. If the core needs something from the UI, take a
  neutral callback, as `osc::Waker` does.
- **The 3D scene** is the crate `scene/` (`omniphony-studio-scene`): `view/`
  and `render/`. wgpu belongs there; a UI toolkit does not, and CI checks that
  too. Its adapter to egui is `src/ui/scene.rs`.
- **Expanding a panel or a section never resizes or moves the 3D viewport.**
  The side panels keep their outer size; expanded content scrolls or clips
  inside them.
- **A panel is laid out as [`PANELS.md`](PANELS.md) says**: a section, groups
  inside it (`ui::group::Group`), rows inside their insets. The group's key
  control goes in its bar, everything else in the inset; a heading is never a
  bare bold label with an `add_space` above it.
- **View state lives in fields**, not in egui's memory (`ctx.data`,
  `ctx.memory`): which section is open, which help card is shown, a panel's
  measured rect.
- **What is remembered, and when**, follows
  [`../docs/persistence-policy.md`](../docs/persistence-policy.md). Display
  and cosmetic state goes into `prefs` the moment it changes; anything that
  changes the render or the engine is only sent to the renderer, and only the
  Save button, the quit prompt and the profile-switch prompt ever save. A new
  `ViewSettings`/`VolumeSettings` field must be classified in
  `prefs::display::every_display_setting_is_classified`.

`tests/architecture.rs` enforces the boundary with a per-file ratchet, and CI
runs it. Every rule stands at zero and the baseline is empty, so a hit is
always a new violation: move the code as the recipes in `ARCHITECTURE.md`
say. Do not raise the baseline; `UPDATE_ARCHITECTURE_BASELINE=allow-increase`
is only used when the maintainer has explicitly asked for it in the
conversation.
