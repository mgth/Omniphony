//! State model reused verbatim from the Tauri Studio host (`src-tauri/src/app_state.rs`,
//! `layouts.rs`). Pure serde + geometry; no UI dependency. Keep in sync with the
//! host until the two hosts share one crate.

pub mod app_state;
pub mod backends;
pub mod binaural;
pub mod engine_files;
pub mod layouts;
pub mod log_lines;
pub mod perceived;
pub mod trails;
