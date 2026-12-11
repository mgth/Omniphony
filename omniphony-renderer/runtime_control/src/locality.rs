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

/// The engines that advertise the probe (one per OSC sender, [`Holder`]),
/// and the probe while there is one.
struct Probe {
    holders: usize,
    file: Option<(String, String)>,
}

static PROBE: Mutex<Probe> = Mutex::new(Probe {
    holders: 0,
    file: None,
});

fn lock() -> std::sync::MutexGuard<'static, Probe> {
    PROBE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Held by each engine that may advertise the probe, for as long as it may:
/// the file exists only while one does, and goes with the last.
pub struct Holder(());

impl Holder {
    pub fn new() -> Self {
        lock().holders += 1;
        Holder(())
    }
}

impl Default for Holder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let mut probe = lock();
        probe.holders = probe.holders.saturating_sub(1);
        if probe.holders == 0 {
            if let Some((path, _)) = probe.file.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// The probe file's path and the token it holds, written the first time an
/// engine holding the probe ([`Holder`]) asks, and kept until the last one
/// goes. `None` with no holder (nothing would remove the file), or when the
/// file could not be written: a client then falls back on the address.
///
/// The file is created anew, never opened if it exists, under a name that
/// holds the token: nothing anyone placed in the shared temporary directory
/// beforehand (a link to another file) can be written through.
pub fn probe() -> Option<(String, String)> {
    let mut probe = lock();
    if probe.holders == 0 {
        return None;
    }
    if probe.file.is_none() {
        probe.file = write_probe();
    }
    probe.file.clone()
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
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // Readable by every account and written by the engine's only, set
    // explicitly rather than left to the umask: a client of another account
    // on this machine (a desktop Studio beside an engine running as a
    // service user) must read it to know it shares the file system, and the
    // token is no secret.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o644);
    }
    let mut file = options.open(&path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o644));
    }
    if file.write_all(token.as_bytes()).is_err() {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some((path.to_string_lossy().into_owned(), token))
}

/// Remove the probe file whoever holds it, as the process ends.
pub fn remove() {
    if let Some((path, _)) = lock().file.take() {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_probe_file_holds_the_advertised_token() {
        // Nobody to remove it: none written.
        assert!(super::probe().is_none());
        let first = super::Holder::new();
        let (path, token) = super::probe().expect("probe written");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), token);
        assert_eq!(token.len(), 32);
        assert_eq!(super::probe().unwrap().1, token);
        // Its name is not predictable: it holds the token.
        assert!(path.contains(&token));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o644);
        }
        // A second engine shares it; the first going leaves it to the second.
        let second = super::Holder::new();
        drop(first);
        assert!(std::path::Path::new(&path).exists());
        assert_eq!(super::probe().unwrap().1, token);
        // The last going removes it; a later engine gets another.
        drop(second);
        assert!(!std::path::Path::new(&path).exists());
        assert!(super::probe().is_none());
        let third = super::Holder::new();
        let (again, other) = super::probe().expect("written again");
        assert_ne!(other, token);
        assert_eq!(std::fs::read_to_string(&again).unwrap(), other);
        drop(third);
        assert!(!std::path::Path::new(&again).exists());
    }
}
