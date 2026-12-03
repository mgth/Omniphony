//! How a client finds out whether it shares a file system with the engine.
//!
//! A client that does may hand the engine a path; one that does not uploads
//! the file into one of the engine's stores (`file_upload`). The address the
//! client reaches the engine at does not tell: through an SSH tunnel an
//! engine on another machine is at `127.0.0.1`. So the engine writes a
//! random token to a file of its own and advertises both in its
//! capabilities (`locality`); a client that reads the same token at that
//! path is on the engine's file system.
//!
//! This is a convenience for the client, never a permission: what a sender
//! may ask is `remote_policy`'s, decided from the transport.

use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;
use std::sync::OnceLock;

/// The probe file's path and the token it holds, written once per process.
/// `None` when the file could not be written: a client then falls back on
/// the address.
pub fn probe() -> Option<&'static (String, String)> {
    static PROBE: OnceLock<Option<(String, String)>> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            let path: PathBuf = std::env::temp_dir()
                .join(format!("omniphony-engine-{}.locality", std::process::id()));
            // Not a secret, only unlikely to be met by chance: the standard
            // library's per-process random keys.
            let token = format!(
                "{:016x}{:016x}",
                std::collections::hash_map::RandomState::new()
                    .build_hasher()
                    .finish(),
                std::collections::hash_map::RandomState::new()
                    .build_hasher()
                    .finish()
            );
            std::fs::write(&path, &token).ok()?;
            Some((path.to_string_lossy().into_owned(), token))
        })
        .as_ref()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_probe_file_holds_the_advertised_token() {
        let (path, token) = super::probe().expect("probe written");
        assert_eq!(&std::fs::read_to_string(path).unwrap(), token);
        assert_eq!(token.len(), 32);
        assert_eq!(super::probe().unwrap().1, *token);
    }
}
