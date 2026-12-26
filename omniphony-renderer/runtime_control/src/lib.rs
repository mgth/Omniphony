// The renderer-state `serde_json::json!` literal in `snapshot.rs` is large; raise
// the macro recursion limit so it expands.
#![recursion_limit = "256"]

pub mod command;
pub mod command_table;
pub mod context;
pub mod file_upload;
pub mod host_control;
pub mod live_control;
pub mod locality;
pub mod osc;
/// The OSC address contract, shared with the Studio.
///
/// Re-exported under its old name so the engine's call sites keep reading
/// `osc_contract::CONTROL_…`; the crate lives outside this workspace because
/// the other end of the wire needs it too, and must not drag the engine in to
/// get it.
pub use omniphony_osc_contract as osc_contract;
pub mod persist;
pub mod remote_policy;
pub mod snapshot;
#[cfg(test)]
mod test_support;

pub use host_control::{HostCapabilities, HostControlHandler};

/// What `orender -V` prints after the name: `<git-describe> Built: <ts>`. The
/// same stamp as [`build_fingerprint`], in the wording the CLI has always used.
pub const CLI_VERSION: &str = concat!(
    env!("VERGEN_GIT_DESCRIBE"),
    " Built: ",
    env!("BUILD_TIMESTAMP")
);

/// Build fingerprint of this workspace build (`<git-describe> (built <ts>)`),
/// stamped by this crate's build.rs. Both renderer hosts (the `orender` CLI
/// and the `liborender` cdylib) link this crate, so the string identifies the
/// engine build regardless of packaging.
pub fn build_fingerprint() -> String {
    format!(
        "{} (built {})",
        env!("VERGEN_GIT_DESCRIBE"),
        env!("BUILD_TIMESTAMP"),
    )
}

/// Absolute path of the process serving this engine — the `orender` binary, or
/// the host (mpv) when the engine is embedded through `liborender`.
///
/// Published alongside the build fingerprint because the fingerprint alone
/// cannot separate two builds of the same commit living in different checkouts,
/// which is exactly the case a client hits when it believes it is driving its
/// own renderer but has silently attached to one another environment left
/// running. Empty when the platform will not tell us.
///
/// Reported as the platform gives it: on Linux, once the binary is rebuilt or
/// replaced under the running process, that is `<path> (deleted)`. The suffix
/// is kept on purpose — it is the only sign that this process runs an older
/// build than the file now at `<path>` — and clients classify it.
pub fn executable_path() -> String {
    std::env::current_exe()
        .ok()
        .map(|path| path.display().to_string())
        .unwrap_or_default()
}
