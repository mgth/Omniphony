//! Whether a file another account could have written is about to be trusted:
//! loaded as native code, or read as the engine's input.
//!
//! Opening a library runs its code (constructors, `DllMain`) before any check
//! of what it is, so what is refused must be refused before it is opened.

use std::io;
use std::path::Path;

/// Why the library at `path` must not be loaded, or `None` when it may:
///
/// - on Windows, a file reached over the network (a UNC path, a mapped drive,
///   a device namespace path): loading it runs another machine's code, and
///   the SMB connection hands that machine the user's NTLM credentials;
/// - on Unix, a file another user could have written: owned by neither root
///   nor this user, writable by every user, or in a folder every user may
///   write without the sticky bit (a planted `/tmp/x.so` belongs to whoever
///   planted it).
///
/// The path is resolved first (symbolic links, `..`), so what is judged is
/// the file that would be opened. An error when it cannot be resolved.
pub fn untrusted_library_reason(path: &Path) -> io::Result<Option<String>> {
    let canonical = std::fs::canonicalize(path)?;
    if is_network_path(path) || is_network_path(&canonical) {
        return Ok(Some(
            "a library on another machine is never loaded (network paths are refused)".into(),
        ));
    }
    let meta = std::fs::metadata(&canonical)?;
    if !meta.is_file() {
        return Ok(Some("not a regular file".into()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Some(reason) = foreign_owner(&meta) {
            return Ok(Some(reason));
        }
        if meta.mode() & 0o002 != 0 {
            return Ok(Some("writable by every user".into()));
        }
        if let Some(dir) = canonical.parent() {
            let dir_mode = std::fs::metadata(dir)?.mode();
            if dir_mode & 0o002 != 0 && dir_mode & 0o1000 == 0 {
                return Ok(Some(format!(
                    "in {}, a folder every user may write",
                    dir.display()
                )));
            }
        }
    }
    Ok(None)
}

/// Why a file is not this user's to trust, on its ownership alone: owned by
/// neither root nor the effective user. `None` when it is.
#[cfg(unix)]
pub fn foreign_owner(meta: &std::fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    (meta.uid() != 0 && meta.uid() != me)
        .then(|| format!("owned by another user (uid {})", meta.uid()))
}

/// Whether `path` names a file through the network or a device namespace:
/// `\\server\share\…`, `\\?\UNC\server\share\…`, `\\.\…`. Always `false` off
/// Windows, where such paths do not exist.
pub fn is_network_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            return matches!(
                prefix.kind(),
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..)
            );
        }
        false
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn network_paths_are_recognised() {
        for network in [
            r"\\attacker\share\x_bridge.dll",
            r"\\?\UNC\attacker\share\x_bridge.dll",
            r"\\.\pipe\x",
        ] {
            assert!(is_network_path(Path::new(network)), "{network}");
        }
        for local in [
            r"C:\Program Files\Omniphony\x_bridge.dll",
            r"\\?\C:\x_bridge.dll",
            r"x_bridge.dll",
        ] {
            assert!(!is_network_path(Path::new(local)), "{local}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_library_anyone_could_have_written_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sys-trust-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let lib = dir.join("x_bridge.so");
        std::fs::write(&lib, b"x").unwrap();
        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(untrusted_library_reason(&lib).unwrap(), None);

        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o757)).unwrap();
        let reason = untrusted_library_reason(&lib)
            .unwrap()
            .expect("world-writable");
        assert!(reason.contains("every user"), "{reason}");
        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A folder every user may write, without the sticky bit /tmp has.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let reason = untrusted_library_reason(&lib)
            .unwrap()
            .expect("open folder");
        assert!(reason.contains("folder"), "{reason}");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(untrusted_library_reason(&lib).unwrap(), None);

        // Judged through a symbolic link: the file it names.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join("link_bridge.so");
        std::os::unix::fs::symlink(&lib, &link).unwrap();
        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert!(untrusted_library_reason(&link).unwrap().is_some());

        assert!(
            untrusted_library_reason(&dir).unwrap().is_some(),
            "a folder"
        );
        assert!(untrusted_library_reason(&dir.join("missing.so")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
