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
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

static PROBE: Mutex<Option<(String, String)>> = Mutex::new(None);

/// The probe file's path and the token it holds, written once per process
/// (again after [`remove`]). `None` when the file could not be written: a
/// client then falls back on the address.
///
/// The file is created anew, never opened if it exists, under a name that
/// holds the token: nothing anyone placed in the shared temporary directory
/// beforehand (a link to another file) can be written through.
pub fn probe() -> Option<(String, String)> {
    let mut probe = PROBE.lock().unwrap_or_else(|e| e.into_inner());
    if probe.is_none() {
        *probe = write_probe();
    }
    probe.clone()
}

fn write_probe() -> Option<(String, String)> {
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
    let path: PathBuf = std::env::temp_dir().join(format!(
        "omniphony-engine-{}-{token}.locality",
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .ok()?;
    if file.write_all(token.as_bytes()).is_err() {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some((path.to_string_lossy().into_owned(), token))
}

/// Remove the probe file, as the engine shuts down. A later [`probe`] writes
/// a new one; a client that read the old path meanwhile finds nothing there
/// and treats the engine as remote, which is always safe.
pub fn remove() {
    let mut probe = PROBE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((path, _)) = probe.take() {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_probe_file_holds_the_advertised_token() {
        let (path, token) = super::probe().expect("probe written");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), token);
        assert_eq!(token.len(), 32);
        assert_eq!(super::probe().unwrap().1, token);
        // Its name is not predictable: it holds the token.
        assert!(path.contains(&token));
        // Removed at shutdown, and written anew (another token) if asked again.
        super::remove();
        assert!(!std::path::Path::new(&path).exists());
        let (again, other) = super::probe().expect("written again");
        assert_ne!(other, token);
        assert_eq!(std::fs::read_to_string(&again).unwrap(), other);
        super::remove();
    }
}
