//! Native egui/wgpu host for Omniphony Studio.
//!
//! Started as phase 0 of the frontend replacement study (see README.md) to
//! answer measurable questions — frame rate under OSC load, idle CPU, resident
//! memory, CJK text, IME — and grown into the Studio itself. It listens to the
//! same OSC addresses as the Tauri Studio, draws objects and speakers in a
//! wgpu viewport hosted by an egui paint callback, and floats fixed-extent
//! panels over the viewport so panel expansion can never resize the scene.

// A GUI application on Windows: no console window opens beside it. Debug
// builds keep theirs for the log.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod panels;
mod prefs;
mod ui;

// The core's modules, bound at the crate root so the UI keeps reading them as
// `crate::model`, `crate::osc`, … . Everything they hold is the core's; this
// crate only draws it.
use omniphony_studio_core::{host, i18n, model, osc, stats};
// The 3D scene is its own crate, for the same reason the core is: a crate
// cannot name a toolkit it does not depend on. Bound here so the app's modules
// keep writing `crate::view::…` and `crate::render::…`.
use omniphony_studio_scene::{render, view};

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "omniphony-studio-egui",
    about = "Omniphony Studio, the native egui/wgpu host"
)]
pub struct Args {
    /// UDP port to listen on for OSC (0 = OS-assigned, printed at startup).
    #[arg(long)]
    pub listen_port: Option<u16>,

    /// Listen without registering or automatically launching a renderer.
    #[arg(long, conflicts_with = "register")]
    pub listen_only: bool,

    /// Register with a live renderer at host:port (e.g. 127.0.0.1:9000) and
    /// keep the heartbeat alive. Defaults to the saved renderer. Controls
    /// modify that renderer; use --listen-only for passive inspection.
    #[arg(long, conflicts_with = "synthetic")]
    pub register: Option<String>,

    /// Number of synthetic moving objects fed over UDP loopback (0 = off).
    /// They travel through the real socket and parser, not a shortcut.
    #[arg(long, default_value_t = 0)]
    pub synthetic: u32,

    /// Synthetic feed rate in Hz.
    #[arg(long, default_value_t = 100.0)]
    pub rate: f32,

    /// Stop the synthetic feed after N seconds (0 = never). Used for the
    /// idle-CPU gate: the window must go quiet once updates stop.
    #[arg(long, default_value_t = 0.0)]
    pub synthetic_stop_after: f32,

    /// Directory of Studio layout files (`layouts/*.yaml`), loaded with the
    /// host's layout loader. A live renderer replaces the selection with its
    /// own `/state/layout`. Default: the `layouts/` shipped with this
    /// executable, else the checkout's.
    #[arg(long, default_value_os_t = default_layouts_dir())]
    pub layouts_dir: PathBuf,

    /// Layout key to show before a renderer sends its own (default: 7.1.4).
    #[arg(long)]
    pub layout_key: Option<String>,

    /// Font file appended as a fallback face, ahead of the system's own font
    /// fallback. Default: none, the system picks a face for the UI language.
    #[arg(long)]
    pub cjk_font: Option<PathBuf>,

    /// Print a stats line to stdout every N seconds while frames run (0 = off).
    #[arg(long, default_value_t = 0.0)]
    pub stats_interval: f32,

    /// Present without vsync, so the frame rate measures rendering headroom
    /// instead of the monitor's refresh rate.
    #[arg(long, default_value_t = false)]
    pub no_vsync: bool,

    /// Listener head model (glTF binary). Missing file → placeholder sphere.
    /// Default: the one shipped in `assets/` with this executable, else the
    /// checkout's.
    #[arg(long, default_value_os_t = default_head_model())]
    pub head_model: PathBuf,

    /// Start with trails disabled (measurements).
    #[arg(long, default_value_t = false)]
    pub no_trails: bool,

    /// Start with the object energy field volume enabled (for tests and
    /// measurements; it is off by default like in the Studio).
    #[arg(long, default_value_t = false)]
    pub object_field: bool,
}

/// The head model file, under `assets/` wherever the assets are.
const HEAD_MODEL_FILE: &str = "la_dame_de_brassempouy_centered.glb";

/// The checkout this binary was built from, for a run from the source tree:
/// the layouts are read from it when nothing ships next to the executable.
/// Resolved at build time, so the run's working directory does not matter.
fn checkout_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate directory has a parent")
}

fn default_layouts_dir() -> PathBuf {
    host::bundle::resource_dir()
        .map(|dir| dir.join("layouts"))
        .unwrap_or_else(|| checkout_root().join("layouts"))
}

/// From a source-tree run, this crate's own `assets/`.
fn default_head_model() -> PathBuf {
    host::bundle::resource_dir()
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
        .join("assets")
        .join(HEAD_MODEL_FILE)
}

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    log::info!(
        "omniphony-studio-egui {} starting",
        env!("CARGO_PKG_VERSION")
    );
    let args = Args::parse();

    let mut wgpu_options = egui_wgpu::WgpuConfiguration::default();
    if args.no_vsync {
        wgpu_options.surface.present_mode = wgpu::PresentMode::AutoNoVsync;
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1400.0, 900.0])
            .with_title("Omniphony Studio"),
        renderer: eframe::Renderer::Wgpu,
        wgpu_options,
        // The Studio installs its own system font fallback, asked in the UI
        // language rather than the system's (`ui::fonts`).
        system_font_fallback: false,
        ..Default::default()
    };

    eframe::run_native(
        "omniphony-studio-egui",
        options,
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx, args.cjk_font.as_deref());
            ui::theme::install(&cc.egui_ctx);
            Ok(Box::new(app::StudioSpike::new(cc, args)?))
        }),
    )
}

/// Append the `--cjk-font` face, when one is given, to both font families,
/// ahead of the system font fallback (`ui::fonts`).
fn install_fonts(ctx: &egui::Context, explicit: Option<&Path>) {
    let Some(path) = explicit else {
        return;
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            log::warn!("[fonts] --cjk-font {}: {err}", path.display());
            return;
        }
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "cjk-fallback".to_owned(),
        Arc::new(egui::FontData::from_owned(bytes)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .push("cjk-fallback".to_owned());
    }
    log::info!("[fonts] fallback face: {}", path.display());
    ctx.set_fonts(fonts);
}
