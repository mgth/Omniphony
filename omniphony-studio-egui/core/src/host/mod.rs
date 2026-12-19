//! Host-side services the Tauri host implemented in `src-tauri/src/` outside
//! the OSC listener: configuration files, runtime-environment overrides and
//! the control layer that turns UI actions into OSC messages.

pub mod audio_config;
pub mod bundle;
pub mod capabilities;
pub mod channels;
pub mod commands;
pub mod config;
pub mod control;
pub mod diagnostics;
pub mod engine_deploy;
pub mod https;
pub mod json_store;
pub mod mpv_bridge;
pub mod peak_hold;
pub mod process;
pub mod room_metres;
pub mod runtime;
pub mod runtime_env;
pub mod services;
pub mod startup;
pub mod timing_stats;
