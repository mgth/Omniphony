# Native Studio architecture: the UI boundary

The native Studio replaced the web frontend by rewriting the UI and keeping the
Rust host almost verbatim. That was possible because Tauri enforced a boundary:
the JavaScript UI reached the renderer only through the host's typed commands
(156 `invoke()` calls to 135 commands) and did not know a single OSC address.

(The web frontend and its Tauri host were removed in 0.7.0, #677. Comments
in this workspace that say a function was ported from the Tauri host, or cite
`src-tauri/…` or `*.js` files, refer to that code; its last version is at
commit
[49372dd6](https://github.com/mgth/Omniphony/tree/49372dd6d10bffbcb2b182603b64f53a3e3a9897/omniphony-studio)
of mgth/Omniphony.)

This crate has to stay as replaceable. egui is a choice, not a foundation: the
day another toolkit serves the Studio better, moving should mean rewriting the
drawing, not re-porting the behaviour. The port lost the boundary on the way in
— panels sent raw OSC, wrote the model and ran timers from draw code — and
three of its regressions came from exactly that (#447). This document states
the boundary and `tests/architecture.rs` enforces it; how it was restored is
recorded in [`docs/archive/studio-egui-boundary-plan.md`](../docs/archive/studio-egui-boundary-plan.md).

## Three tiers

| Tier | Where | Owns | Must not |
|---|---|---|---|
| **Core** | `core/`, the crate `omniphony-studio-core`: `model/`, `osc/`, `host/`, `i18n.rs`, `stats.rs` | the renderer protocol, the application and session state, everything that happens over time, all I/O | depend on any UI crate |
| **Scene** | `scene/`, the crate `omniphony-studio-scene`: `view/`, `render/` | what the 3D scene shows, and the wgpu that draws it | depend on a UI toolkit |
| **UI** | this crate: `app.rs`, `main.rs`, `panels/`, `prefs/`, `ui/` | drawing, input, view state (camera, selection, tabs, text being typed), native dialogs | spell an OSC address, send raw control messages, write the model, do I/O, run periodic behaviour |

The live model is `Live`, in `core/src/model/live.rs`: the reused `AppState` and
what the Studio keeps beside it. `core/src/osc/dispatch.rs` applies the
renderer's events to it, and says what each one changed. A state message that
is one value for one field needs no event: its row of `SCALAR_STATE`, in
`core/src/osc/parser.rs`, holds the assignment and what it changes.

The UI depends on the core and the scene, never the reverse; the scene depends
on the core. The app binds both at its root (`use omniphony_studio_core::{model,
osc, …}` and `use omniphony_studio_scene::{render, view};` in `main.rs`), so UI
code still names them `crate::model`, `crate::view`, … .

The scene is the part a migration carries over rather than rewrites, and it is
a crate so that the compiler says so. `view` works in `view::screen` — a
`ScreenPos`, a `ScreenRect`, unmultiplied `[u8; 4]`, and a `Shape` for the
overlay it composes but does not paint. `render` offers
`SceneRenderer::new(device, target_format, samples, head)` with a public
`prepare` and `paint`, which is the whole of what a host must call.
`src/ui/scene.rs` is the only file that knows both vocabularies.

## Rules

The core's side is held by the toolchain:

- **The core cannot import the UI.** It is a separate crate the app depends
  on, so there is no path back.
- **No UI crate in the core's graph.** A CI step fails when egui, eframe,
  wgpu, winit, accesskit or rfd appears in `cargo tree -p omniphony-studio-core`.
- **No toolkit in the scene's graph.** The same step for
  `omniphony-studio-scene`, minus wgpu: the scene *is* wgpu, and a toolkit
  there would mean the 3D engine had been tied to one again.
- **The UI cannot extend the model.** Rust's orphan rule rejects an
  `impl AppState` or `impl Live` outside the core crate. Build the view's own
  type instead (`LatencyView::of(&AppState)`).
- **The UI cannot write the model.** `SharedState::read()` hands out a
  `ModelRead`, which derefs to `Live` and not `&mut Live`. Every field of
  `SharedState` that holds interior mutability — the model, the control
  channel, the watchdog, the renderer child — is `pub(crate)`, so there is no
  second way in either.

The UI's side is held by the ratchet. **Every rule stands at zero**: the
baseline is empty, so any of these is now a new violation, never a pre-existing
one.

The rule ids:

| Rule | What it forbids in the UI crate |
|---|---|
| `osc-address` | a string literal starting with `/omniphony/` |
| `raw-send` | `ctl.send*(…)`, `control.send(…)`, `.send(Control::…)` on a queue of any name, `Control` imported under another name |
| `side-effect` | spawning a thread or process, `thread::sleep`, file or network I/O (`fs::…`, `UdpSocket`, `to_socket_addrs`, `ureq`) |
| `frame-tick` | defining a `maintain_*` function |
| `save-config` | saving the renderer's config (`request_save_config(…)`, `SaveAndSwitch`) anywhere but the Save button, the quit prompt and the profile-switch prompt — see [`docs/persistence-policy.md`](../docs/persistence-policy.md) |

The `side-effect` rule has one exemption, written into the test with its
reason: `src/main.rs` reads the CJK font once, before the first frame. The
head mesh is not one: its loader is `scene/src/render/head.rs`, in the scene
crate, which this scan does not cover. Native file *dialogs* are UI and
allowed; reading or writing the file the user picked is I/O and belongs to the
core.

Not machine-checked, same rule:

- **Draw code never checks a deadline.** A deadline belongs to a core service
  that returns it, and something must wake for it. A check placed in a section's
  draw function runs only while that section is on screen: the speaker-test
  safety stop did exactly that, and kept a test tone playing behind a
  collapsed panel.
- **The model holds codes, not translated text.** Translation happens when
  drawing.
- **State another toolkit would need lives in fields**, not in egui's memory
  (`ctx.data`, `ctx.memory`): which section is open, which help card is shown,
  a panel's measured rect.

## Recipes

### A new control

1. In `core/src/host/commands/<area>.rs`, write — or first look for — a typed
   function, such as `pub fn control_master_gain(state: &SharedState, gain: f32)`
   in `gain.rs`. It clamps, applies the optimistic value to the model through
   `state.inner`, and sends with `send`, in `mod.rs`. Apply what it *sent*, not
   what it was given: a value the command rejected and the panel applied
   anyway reads as accepted. A realtime control stamps its message from
   `state.realtime_seq` inside the command, as the gain commands do: the
   counter is private to the core, and a panel never numbers a message. Some
   of the functions ported from the Tauri host are still unused: check that
   the one you reuse still sends what the panel sends today.
2. The panel calls it:
   `crate::host::commands::gain::control_master_gain(&self.host, gain)`. A
   control that already has its command reuses it: the head radius slider
   calls `binaural::control_binaural_head_radius`.

The address then lives only in the core, which names it from the shared
contract crate (`../osc-contract`) rather than spelling it: declare a new
address there first.

### Something that happens over time

A service in `core/src/host/services/` with explicit state and
`fn tick(&mut self, state: &SharedState, now: Instant) -> Tick`, returning
whether the model changed and when it is next due. Add it to `Services` and it
runs on the core's own clock thread, which sleeps until the earliest deadline
or until something nudges it. The UI declares what it wants
(`set_idle_feed_wanted(true)` when the pane opens, `set_overlay_prefs` every
draw) rather than the service reading UI state.

Take `now` rather than reading the clock, so the test can drive time. Never
check a deadline from draw code: on Wayland eframe runs no pass at all while
the window is minimised, so a timer hung off a frame stops with the frames.

### I/O, threads and processes

In a host service. Anything that can block — DNS, HTTP, spawning or waiting on
a process, large files — runs off the UI thread and reports back through state
the UI reads, plus a repaint request. `services::jobs::run` is the general
form: it takes a closure, runs it on a named thread, and hands back a
`Receiver` the UI polls.

### New state

Application and session state (what a test is doing, what was last sent, when
something expires) belongs to the core. View state (camera, selection, the open
tab, the text being typed) belongs to the UI, in `StudioSpike` or in a
per-panel struct. For an independent panel, follow `panels/profiles.rs`:
`ProfilePanel::show` takes a core `Snapshot` and returns an optional typed
`Action`. Only the small application adapter needs `SharedState`; the core
validates the intent against current state. Tests can feed snapshots and input
frames without constructing the application or a renderer.

## The ratchet

`tests/architecture.rs` scans `src/` lexically — comments skipped, string
literals looked into only by `osc-address` — and counts each rule's violations
per file. `tests/architecture-baseline.txt` holds what is left; it started at
the port's 129 addresses, 131 raw sends, 77 model writes, 7 side effects and 9
frame ticks, and is now empty. `cargo test` fails when:

- **a count grew.** Move the code as the recipes above say. Raising the
  baseline (`UPDATE_ARCHITECTURE_BASELINE=allow-increase`) is the maintainer's
  decision, made explicitly, never a way to get a change through;
- **a count shrank.** Record the progress in the same PR:

  ```bash
  UPDATE_ARCHITECTURE_BASELINE=1 cargo test --test architecture
  ```

  This mode rewrites the file only when nothing grew;
- **a file sits in no declared module.** Declare the module in `MODULES` in
  the test if it draws; if it holds protocol, state or behaviour, it belongs in
  `core/`.

Two PRs that each lower the same line conflict on the baseline. Regenerate
after the rebase; do not merge the two numbers by hand.

A rule is deleted from the test once the compiler enforces it. The crate split
retired three that way — `toolkit-in-core`, `core-imports-ui` and `model-impl`
— and the read-only handle retired `model-write`: with no `&mut Live` to be
had, the scanner had nothing left to find that the compiler would not. A rule
at zero is not deleted otherwise: `osc-address`, `raw-send`, `side-effect`,
`frame-tick` and `save-config` all stand at zero and stay as cheap tripwires.
`toolkit-in-scene` lasted two commits: the scene became a crate, and a crate
cannot name a toolkit it does not depend on.

Retiring `model-write` was worth more than the line it saved. A lexical scan
reads one line at a time, so a member chain split across lines slipped past it
— `.app\n.live_options\n.field = None` was a model write in a panel that the
rule never counted, and `live.log.clear()` was another. The compiler found
both the moment the handle stopped derefing mutably.
