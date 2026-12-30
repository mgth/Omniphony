//! Headless decode→render engine for the `orender` spatial audio renderer.
//!
//! This crate hosts the host-agnostic decode→render session: load a format
//! decoder bridge plugin, push raw packets through it, turn the decoded
//! PCM + spatial metadata into VBAP-rendered multichannel PCM, and (optionally)
//! expose OSC live control. It performs **no audio I/O** — no stdin input, no
//! PipeWire/ASIO output, no latency regulation. Those stay in the host:
//!
//! - the `orender` CLI binary wraps this with stdin input + PipeWire/ASIO output,
//! - `orender_ffi` (liborender.so) wraps it for the mpv integration, where mpv
//!   owns audio output and A/V sync.

pub mod bridge_loader;
pub mod bridge_set;
pub mod channel_layout;
pub mod channel_objects;
pub mod decode_step;
pub mod degraded;
pub mod diag_cadence;
pub mod engine;
pub mod events;
pub mod frame_pipeline;
pub mod head_tracker;
mod look_ahead;
pub mod object_curves;
pub mod object_gen;
pub mod object_name;
pub mod osc;
pub mod osc_settings;
pub mod overlay;
pub mod pairing_client;
pub mod phantom_extract;
mod phantom_spectral;
pub mod render;
pub mod render_metering;
pub mod renderer_build;
pub mod spatial;
pub mod start_layout;
mod stft;
pub mod stream_state;
pub mod table_file;
pub mod virtual_bed;

pub use channel_layout::label_for_speaker_name;
pub use degraded::{NoBridgeRuntime, NoBridgeSetup};
pub use diag_cadence::DiagPublishCadence;
pub use engine::{DecodeThreadMode, Engine, LookAheadMode, OscOptions, RenderedAudio};
pub use osc::{ObjectMeta, OscSender};
pub use osc_settings::{OscOverrides, OscSettings};
/// The shared omniphony config (`~/.config/omniphony/config.yaml`) + its path,
/// re-exported so hosts default to the SAME config as the `orender` CLI + studio
/// (bridge path, layout, OSC settings, render params).
pub use renderer::config::{
    Config, RenderConfig, default_config_path, migrate_legacy_windows_config,
};
/// Per-environment runtime overrides (`OMNIPHONY_OSC_PORT`, `OMNIPHONY_CONFIG_DIR`,
/// `OMNIPHONY_INPUT_PIPE`), re-exported so embedding hosts resolve the same
/// workflow namespace defaults as the `orender` CLI.
pub use renderer::runtime_env;
pub use virtual_bed::{build_virtual_bed_events, build_virtual_bed_objects};

/// Install the shared live-log logger used by the engine.
///
/// This is the SAME logger the `orender` CLI installs: it writes to stderr **and**
/// buffers records that the OSC listener streams to connected clients (Studio's
/// log panel). Embedding hosts that drive the engine over OSC — notably
/// `orender_ffi` (liborender.so for mpv) — must call this instead of a plain
/// `env_logger`, otherwise `log::*` diagnostics never reach OSC clients.
///
/// `level` is the initial runtime verbosity (OSC-adjustable later via
/// `/omniphony/control/log_level`). Returns `Err` if a global logger is already
/// installed; callers should guard with their own `Once` and ignore that error.
pub fn init_live_logging(level: log::LevelFilter, json: bool) -> Result<(), log::SetLoggerError> {
    live_log::init_logger(level, json)
}
