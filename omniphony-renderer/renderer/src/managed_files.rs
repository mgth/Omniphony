//! The engine's own folders for the files a client hands it: HRTF and BRIR
//! sets, correction filters, test clips (`docs/remote-control.md`, part A).
//!
//! A client on another machine never names a path on the engine's machine.
//! It uploads a file into one of these stores, under the config directory,
//! and names it there: a bare file name wherever a path is taken
//! (`sofa:<name>`, a speaker's `correctionFilter`, the object test's clip).
//! [`locate`] is what turns such a name into the path that is opened; a path
//! (anything with a directory in it) is left as it is, for a client on the
//! machine and for `config.yaml`.
//!
//! The scriptable backend's files have their own per-backend store, older
//! than these: [`crate::backend_files`].

use std::path::{Path, PathBuf};

/// One of the engine's folders, by what it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Store {
    /// SOFA files: HRTF sets and room responses (BRIR).
    Hrtf,
    /// Speaker correction filters (impulse responses).
    Filters,
    /// Clips the object test plays.
    Clips,
}

impl Store {
    pub const ALL: [Store; 3] = [Store::Hrtf, Store::Filters, Store::Clips];

    /// The folder's name under the config directory, and the store's name on
    /// the wire.
    pub fn name(self) -> &'static str {
        match self {
            Store::Hrtf => "hrtf",
            Store::Filters => "filters",
            Store::Clips => "clips",
        }
    }

    pub fn from_name(name: &str) -> Option<Store> {
        Store::ALL
            .into_iter()
            .find(|store| store.name() == name.trim())
    }

    /// The largest file the store takes: what its reader accepts.
    pub fn max_bytes(self) -> u64 {
        match self {
            // A room response set can be that large (the BRIR reader's bound).
            Store::Hrtf => 4 << 30,
            Store::Filters => 64 << 20,
            Store::Clips => crate::object_test::clip::CLIP_MAX_FILE_BYTES,
        }
    }

    /// File name extensions the store takes, lowercase.
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            Store::Hrtf => &["sofa"],
            Store::Filters => &["wav"],
            Store::Clips => &["wav"],
        }
    }

    /// Why a file's first bytes are not what the store holds, if they are
    /// not: a cheap check that an upload is the kind of file it is named as,
    /// before it can be selected. The store's reader still validates it in
    /// full when it is opened.
    pub fn check_header(self, name: &str, head: &[u8]) -> Result<(), String> {
        let ext = extension_of(name);
        let ok = match ext.as_str() {
            // HDF5 (netCDF-4), what a SOFA file is.
            "sofa" => head.starts_with(b"\x89HDF\r\n\x1a\n"),
            "wav" => {
                head.len() >= 12
                    && (&head[..4] == b"RIFF" || &head[..4] == b"RF64")
                    && &head[8..12] == b"WAVE"
            }
            _ => false,
        };
        if ok {
            Ok(())
        } else {
            Err(format!("{name}: not a .{ext} file"))
        }
    }
}

fn extension_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// The longest store name: what a file system takes for one component.
pub const MAX_NAME_BYTES: usize = 255;

/// `handle` as a name in a store: itself when it is a bare file name, with
/// nothing that could leave the folder, that every system the engine runs on
/// can create. `None` for a path, `.`, `..`, an empty name, one longer than
/// [`MAX_NAME_BYTES`], or one Windows refuses or reads otherwise: a drive or
/// a stream (`c:x`), a character it does not allow in a name (`<>"|?*`, a
/// control character), a trailing dot or space, a device name (`CON`,
/// `NUL`, `COM1`… with any extension).
pub fn store_name(handle: &str) -> Option<&str> {
    let name = handle.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > MAX_NAME_BYTES
        || name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        || name.chars().any(char::is_control)
        || name.ends_with(['.', ' '])
        || is_windows_device_name(name)
        || Path::new(name).file_name().and_then(|f| f.to_str()) != Some(name)
    {
        return None;
    }
    Some(name)
}

/// Whether Windows reads `name` as a device, whatever its extension.
fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper.len() == 4
        && upper.as_bytes()[3].is_ascii_digit())
}

/// Whether `handle` is a name `store` takes: a bare name with one of its
/// extensions.
pub fn is_store_name(store: Store, handle: &str) -> bool {
    store_name(handle).is_some_and(|name| store.extensions().contains(&extension_of(name).as_str()))
}

/// The config directory the stores live in.
pub fn config_dir() -> Option<PathBuf> {
    crate::config::default_config_path().and_then(|path| path.parent().map(Path::to_path_buf))
}

/// The folder of `store`, under `config_dir`.
pub fn store_dir(config_dir: &Path, store: Store) -> PathBuf {
    config_dir.join(store.name())
}

/// The path to open for `handle`: a bare name found in `store` is that file;
/// anything else is the path it already was (a path given on the machine or
/// in `config.yaml`, or a bare name relative to the working directory, as
/// before the stores).
pub fn locate(store: Store, handle: &str) -> PathBuf {
    locate_in(config_dir().as_deref(), store, handle)
}

/// [`locate`] with the config directory given.
pub fn locate_in(config_dir: Option<&Path>, store: Store, handle: &str) -> PathBuf {
    if let (Some(dir), Some(name)) = (config_dir, store_name(handle)) {
        let stored = store_dir(dir, store).join(name);
        if stored.is_file() {
            return stored;
        }
    }
    PathBuf::from(handle)
}

/// The files of `store`, by name, with their sizes: what a client on another
/// machine may select. Sorted; unreadable entries and sub-folders are left
/// out, and so are uploads in progress.
pub fn list(config_dir: &Path, store: Store) -> Vec<(String, u64)> {
    let mut files: Vec<(String, u64)> = std::fs::read_dir(store_dir(config_dir, store))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            let name = entry.file_name().into_string().ok()?;
            (meta.is_file() && is_store_name(store, &name)).then_some((name, meta.len()))
        })
        .collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name is taken only if every system the engine runs on can create
    /// it: what Windows refuses is refused everywhere, before any byte.
    #[test]
    fn a_store_name_is_one_windows_can_create() {
        for ok in [
            "Room A.wav",
            "left.wav",
            "com10.wav",
            "console.wav",
            "a.b.wav",
        ] {
            assert_eq!(store_name(ok), Some(ok), "{ok}");
        }
        let long = format!("{}.wav", "n".repeat(MAX_NAME_BYTES));
        for refused in [
            r#"Room "A".wav"#,
            "a<b.wav",
            "a|b.wav",
            "what?.wav",
            "star*.wav",
            "tab\tname.wav",
            "trailing.wav.",
            "CON.wav",
            "nul.wav",
            "com1.wav",
            "LPT9.sofa",
            long.as_str(),
        ] {
            assert_eq!(store_name(refused), None, "{refused:?}");
        }
    }

    /// A folder of this test's own, removed when the guard drops.
    struct TestDir(PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("managed-files-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_store_name_is_a_bare_file_name() {
        assert_eq!(store_name("kemar.sofa"), Some("kemar.sofa"));
        assert_eq!(store_name("  kemar.sofa "), Some("kemar.sofa"));
        for path in [
            "",
            ".",
            "..",
            "/etc/passwd",
            "a/b.sofa",
            "..\\b.sofa",
            "c:b.sofa",
            "b.sofa:stream",
            "a\0b",
        ] {
            assert_eq!(store_name(path), None, "{path:?}");
        }
    }

    #[test]
    fn a_store_takes_its_own_kinds_of_file_only() {
        assert!(is_store_name(Store::Hrtf, "Kemar.SOFA"));
        assert!(!is_store_name(Store::Hrtf, "kemar.wav"));
        assert!(is_store_name(Store::Filters, "left.wav"));
        assert!(!is_store_name(Store::Filters, "left.so"));
        assert!(!is_store_name(Store::Clips, "../clip.wav"));
    }

    #[test]
    fn a_name_is_found_in_its_store_and_a_path_is_left_alone() {
        let dir = TestDir::new("locate");
        let store = store_dir(dir.path(), Store::Filters);
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("left.wav"), b"x").unwrap();
        assert_eq!(
            locate_in(Some(dir.path()), Store::Filters, "left.wav"),
            store.join("left.wav")
        );
        // Not in the store: the name as it was given.
        assert_eq!(
            locate_in(Some(dir.path()), Store::Filters, "right.wav"),
            PathBuf::from("right.wav")
        );
        // In another store: not found from this one.
        assert_eq!(
            locate_in(Some(dir.path()), Store::Clips, "left.wav"),
            PathBuf::from("left.wav")
        );
        assert_eq!(
            locate_in(Some(dir.path()), Store::Filters, "/abs/left.wav"),
            PathBuf::from("/abs/left.wav")
        );
    }

    #[test]
    fn a_listing_holds_the_store_s_files_only() {
        let dir = TestDir::new("list");
        let store = store_dir(dir.path(), Store::Hrtf);
        std::fs::create_dir_all(store.join("sub.sofa")).unwrap();
        std::fs::write(store.join("b.sofa"), b"12").unwrap();
        std::fs::write(store.join("a.sofa"), b"1").unwrap();
        std::fs::write(store.join("a.sofa.part"), b"1").unwrap();
        std::fs::write(store.join("notes.txt"), b"1").unwrap();
        assert_eq!(
            list(dir.path(), Store::Hrtf),
            vec![("a.sofa".to_string(), 1), ("b.sofa".to_string(), 2)]
        );
        assert!(list(dir.path(), Store::Clips).is_empty());
    }

    #[test]
    fn a_header_is_checked_against_the_name() {
        assert!(
            Store::Hrtf
                .check_header("a.sofa", b"\x89HDF\r\n\x1a\n....")
                .is_ok()
        );
        assert!(Store::Hrtf.check_header("a.sofa", b"MZ\x90\0").is_err());
        assert!(
            Store::Filters
                .check_header("a.wav", b"RIFF\0\0\0\0WAVEfmt ")
                .is_ok()
        );
        assert!(Store::Filters.check_header("a.wav", b"\x7fELF").is_err());
        assert!(Store::Clips.check_header("a.flac", b"fLaC\0").is_err());
    }
}
