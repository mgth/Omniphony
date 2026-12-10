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

/// The longest name an upload may create: what a file system takes for one
/// component.
pub const MAX_NAME_BYTES: usize = 255;

/// `handle` as a name in a store: itself when it is a bare file name, with
/// nothing that could leave the folder. `None` for a path, `.`, `..`, an
/// empty name, or a name Windows reads as a drive or a stream (`c:x`).
/// Files already in a store are found and listed under this rule; what an
/// upload may create is [`creatable_store_name`].
pub fn store_name(handle: &str) -> Option<&str> {
    let name = handle.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':', '\0'])
        || Path::new(name).file_name().and_then(|f| f.to_str()) != Some(name)
    {
        return None;
    }
    Some(name)
}

/// A [`store_name`] an upload may create on any system the engine runs on:
/// at most [`MAX_NAME_BYTES`], none of what Windows refuses or reads
/// otherwise (`<>"|?*`, a control character, a trailing dot or space, a
/// device name such as `CON`, `NUL`, `COM1`, with any extension). Checked at
/// an upload's `begin`, so a name the engine's system cannot create is
/// refused before any byte rather than at the final rename. Not applied to
/// files already in a store: one a Unix engine holds under such a name is
/// still found and listed.
pub fn creatable_store_name(handle: &str) -> Option<&str> {
    let name = store_name(handle)?;
    // As sent: a leading or trailing space is not trimmed into another name.
    if name != handle
        || name.len() > MAX_NAME_BYTES
        || name.contains(['<', '>', '"', '|', '?', '*'])
        || name.chars().any(char::is_control)
        || name.ends_with(['.', ' '])
        || is_windows_device_name(name)
    {
        return None;
    }
    Some(name)
}

/// Whether Windows reads `name` as a device, whatever its extension
/// (`COM1`…`COM9`, `LPT1`…, and their superscript-digit spellings too).
fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let mut chars = upper.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let rest: Vec<char> = chars.collect();
    (prefix == "COM" || prefix == "LPT")
        && rest.len() == 1
        && (rest[0].is_ascii_digit() || matches!(rest[0], '¹' | '²' | '³'))
}

/// Whether `handle` is a name `store` takes: a bare name with one of its
/// extensions.
pub fn is_store_name(store: Store, handle: &str) -> bool {
    store_name(handle).is_some_and(|name| store.extensions().contains(&extension_of(name).as_str()))
}

/// Whether an upload into `store` may create `handle`: a
/// [`creatable_store_name`] with one of the store's extensions.
pub fn is_creatable_store_name(store: Store, handle: &str) -> bool {
    creatable_store_name(handle)
        .is_some_and(|name| store.extensions().contains(&extension_of(name).as_str()))
}

/// The directory of the config the engine in this process runs from, once
/// it says so ([`set_active_config`]).
static ACTIVE_CONFIG_DIR: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// The engine in this process runs from the config at `path`: its stores,
/// its remote-control identity and client registry are next to it, not in
/// the default config directory. Two engines started under one account with
/// `--config` files in different directories share none of them.
pub fn set_active_config(path: &Path) {
    // Where the file is, not where a relative name would later point if
    // the working directory changed.
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    *ACTIVE_CONFIG_DIR.write().unwrap_or_else(|e| e.into_inner()) = Some(dir);
}

/// Back to the default directory (tests only: an engine keeps its config).
#[cfg(test)]
pub(crate) fn clear_active_config() {
    *ACTIVE_CONFIG_DIR.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The config directory the stores live in: the active config's
/// ([`set_active_config`]), else the default one.
pub fn config_dir() -> Option<PathBuf> {
    ACTIVE_CONFIG_DIR
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .or_else(|| {
            crate::config::default_config_path()
                .and_then(|path| path.parent().map(Path::to_path_buf))
        })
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

    /// An engine run from a config elsewhere keeps its stores there: a name
    /// selected is found next to that config, not in the default directory.
    #[test]
    fn the_stores_follow_the_active_config() {
        let dir = std::env::temp_dir().join(format!("active-config-{}", std::process::id()));
        let filters = store_dir(&dir, Store::Filters);
        std::fs::create_dir_all(&filters).unwrap();
        std::fs::write(filters.join("room.wav"), b"RIFF").unwrap();
        set_active_config(&dir.join("config.yaml"));
        assert_eq!(config_dir().as_deref(), Some(dir.as_path()));
        assert_eq!(locate(Store::Filters, "room.wav"), filters.join("room.wav"));
        // A relative name is taken where it is now.
        set_active_config(Path::new("config.yaml"));
        let here = std::env::current_dir().unwrap();
        assert_eq!(config_dir().as_deref(), Some(here.as_path()));
        clear_active_config();
        assert_ne!(config_dir().as_deref(), Some(dir.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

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
            assert_eq!(creatable_store_name(ok), Some(ok), "{ok}");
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
            "COM\u{b9}.wav",
            "Room.wav ",
            " Room.wav",
            long.as_str(),
        ] {
            assert_eq!(creatable_store_name(refused), None, "{refused:?}");
        }
        // Already in a store (a Unix engine's): still found and listed.
        assert_eq!(store_name("nul.wav"), Some("nul.wav"));
        assert_eq!(store_name(r#"Room "A".wav"#), Some(r#"Room "A".wav"#));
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
