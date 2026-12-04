//! Head-tracker hardware through the `omniphony-tracker` helper.
//!
//! Tracker hardware (the Waves Nx over Bluetooth LE, Sony's Head Tracker app
//! over its local UDP port) stays out of the engine's address space: a
//! separate executable talks to it and prints poses on its stdout.
//!
//! - [`protocol`]: the helper's stdout lines (`P x y z w`, `S {json}`).
//! - [`resolve`]: where the helper executable is looked for.
//! - [`protection`]: whether a service may trust the helper installed next
//!   to it (its permissions).
//!
//! Nothing here starts the helper yet: the supervisor that does comes next.

pub mod protection;
pub mod protocol;
pub mod resolve;

/// A folder of its own for one test that writes files.
///
/// Its name carries the process id and a per-process counter, so two test
/// runs at once (two `cargo test` of the same build, or the same test
/// binary run twice) never share a folder: one run never removes or
/// rewrites the files another is checking. It is created next to the test
/// binary, on the build's disk, and removed when dropped, also when the test
/// panics.
#[cfg(test)]
pub(crate) struct ScratchDir(std::path::PathBuf);

#[cfg(test)]
impl ScratchDir {
    pub(crate) fn new(name: &str) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!(
                "{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        // A folder left by an earlier process that had this id.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod scratch_tests {
    use super::ScratchDir;

    /// Two folders asked for under one name are distinct, exist while held,
    /// and are gone once dropped.
    #[test]
    fn each_scratch_dir_is_its_own_and_removed_on_drop() {
        let (a, b) = (
            ScratchDir::new("orender-scratch"),
            ScratchDir::new("orender-scratch"),
        );
        assert_ne!(a.path(), b.path());
        assert!(a.path().is_dir() && b.path().is_dir());
        let (pa, pb) = (a.path().to_path_buf(), b.path().to_path_buf());
        drop((a, b));
        assert!(!pa.exists() && !pb.exists());
    }
}
