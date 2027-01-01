# omniphony-studio-egui

Omniphony Studio, the native egui/wgpu app. It replaced the Tauri web
frontend, which was removed in 0.7.0 (#677). The port is documented in the
archive: phase 0 (the spike and its measurements) in
[`studio-native-ui-spike.md`](../docs/archive/studio-native-ui-spike.md), phase 1
(viewport parity with the three.js scene) in
[`studio-native-ui-phase1.md`](../docs/archive/studio-native-ui-phase1.md), phase 2
(the panels) in
[`studio-native-ui-phase2.md`](../docs/archive/studio-native-ui-phase2.md).

The toolkit-free core owns OSC, state and domain behavior. The scene is a
separate wgpu crate; the frontend owns drawing and view state. Start with the
[contributor guide](CONTRIBUTING.md) for build commands, a first control and
upgrade checks. The [completion plan](../docs/studio-native-completion.md)
records current acceptance gaps; the phase reports above are historical.

## Layout

| Path | Role |
|---|---|
| `core/` | `omniphony-studio-core`, the crate with no UI dependency: |
| `core/src/osc/` | UDP listener, register/heartbeat, control channel; `dispatch.rs` applies events to the model |
| `core/src/model/` | `live.rs`, the whole live model, around `AppState`, `RoomRatio` and layouts (first copied from the Tauri host) |
| `core/src/host/` | Everything outside the listener: the command handlers (ported from the Tauri host), the OSC config, the preferences file, peak hold, timing stats |
| `core/src/i18n.rs` | Strings, resolved against the catalogues in `i18n/` |
| `src/main.rs` | CLI, fonts (system CJK fallback face), eframe launch |
| `src/app.rs` | Panels, camera input, picking, gain-table subscriptions, stats |
| `src/prefs/` | What the UI remembers across launches (the file I/O is the core's) |
| `src/ui/` | The Studio's look: theme, side-panel geometry, sections, generic widgets, file dialogs |
| `src/panels/` | The panels themselves, one module per group of sections |
| `PANELS.md` | How a panel is laid out: the section, its groups, their insets and rows |
| `scene/src/view/` | Model → frame: objects, speakers, room, trails, volumes |
| `scene/src/render/` | wgpu renderer hosted by an `egui_wgpu::Callback`; camera; head glTF; volumes |
| `i18n/` | The string catalogues, one JSON file per locale (the web Studio, removed in 0.7.0, imported them too) |
| `assets/` | The head model and the desktop icons |

The core is its own crate so that egui can be replaced the way the web
frontend was: see [`ARCHITECTURE.md`](ARCHITECTURE.md). CI keeps UI crates out of
its dependency graph and `tests/architecture.rs` keeps protocol and behaviour
out of the UI; [`docs/archive/studio-egui-boundary-plan.md`](../docs/archive/studio-egui-boundary-plan.md)
records how the boundary was restored.

## Build and run

The compiler is the one `rust-toolchain.toml` pins for this directory; the
minimum is each manifest's `rust-version`.

```bash
cd omniphony-studio-egui
cargo run --release -- --synthetic 24 --rate 100 --stats-interval 1
```

Flags: `--register host:port` (live renderer; controls can modify it),
`--listen-port N`, `--layouts-dir dir`, `--layout-key 7.1.4`,
`--head-model path.glb`, `--cjk-font path`, `--object-field`, `--no-trails`,
`--no-vsync`, `--synthetic-stop-after S`.

The layouts and the head model default to the copies shipped next to the
executable (`layouts/`, `assets/` — the release archive's layout, or a
package's `share/omniphony-studio-egui/`) and, for a checkout build, to the
checkout's `layouts/` and this crate's `assets/`; the working directory plays
no part. The renderer is found
the same way: next to the executable, then on `PATH`, then the checkout's
build.

## Shipping

Every `v*` release attaches one archive per platform,
`omniphony-studio-egui-<tag>-<platform>.{tar.gz,zip}`, holding the Studio, the
`orender` renderer and the `omniphony-tracker` head-tracker helper built from
the same commit, the layouts and the head model (`.github/workflows/release.yml`).
Arch users have `packaging/arch/omniphony-studio`, which depends on the
`orender` package (renderer and helper) instead of bundling them.

![phase 2, the panels over the phase 1 viewport](../assets/studio-phase2-screenshot.png)

`scripts/measure.sh [objects] [rate] [feed_secs]` reproduces the phase 0
gate measurements (frame rate under load, idle CPU, RSS).
