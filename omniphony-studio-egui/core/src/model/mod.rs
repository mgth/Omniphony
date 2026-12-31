//! The state the Studio holds. [`live`] is the whole of it: `AppState` and what
//! is kept beside it (its trails, log lines and engine files have their own
//! modules). No UI dependency.
//!
//! `app_state` and `layouts` were first copied from the Tauri host, removed in
//! 0.7.0.

pub mod app_state;
pub mod backends;
pub mod binaural;
pub mod engine_files;
pub mod layouts;
pub mod live;
pub mod log_lines;
pub mod perceived;
pub mod trails;
