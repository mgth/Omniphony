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

/// The default config directory: where the stores of an engine run without
/// a config file of its own are.
pub fn config_dir() -> Option<PathBuf> {
    crate::config::default_config_path().and_then(|path| path.parent().map(Path::to_path_buf))
}

/// Where one engine's stores are: next to the config it runs from (its
/// `--config`, else the default one), and nowhere another engine of the
/// same process can move them.
///
/// A handle on that engine's config path ([`RendererControl::stores`]), so a
/// clone follows the path wherever it is set, and costs a reference count:
/// loads on the audio thread's behalf carry one to their worker.
///
/// [`RendererControl::stores`]: crate::live_params::RendererControl::stores
#[derive(Clone, Default)]
pub struct StoreRoot(Option<std::sync::Arc<parking_lot::Mutex<Option<PathBuf>>>>);

impl StoreRoot {
    /// The root that follows `config_path`.
    pub fn following(config_path: std::sync::Arc<parking_lot::Mutex<Option<PathBuf>>>) -> Self {
        Self(Some(config_path))
    }

    /// The directory the stores are under: that of the config file (made
    /// absolute where it is set, `RendererControl::set_config_path`; a path
    /// still relative is taken against the working directory), else the
    /// default config directory.
    pub fn dir(&self) -> Option<PathBuf> {
        let config = self.0.as_ref().and_then(|path| path.lock().clone());
        match config {
            Some(path) => {
                let path = std::path::absolute(&path).unwrap_or(path);
                Some(match path.parent() {
                    Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
                    _ => PathBuf::from("."),
                })
            }
            None => config_dir(),
        }
    }

    /// The path to open for `handle` in this engine's `store`
    /// ([`locate_in`]).
    pub fn locate(&self, store: Store, handle: &str) -> PathBuf {
        locate_in(self.dir().as_deref(), store, handle)
    }
}

impl std::fmt::Debug for StoreRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("StoreRoot").field(&self.dir()).finish()
    }
}

/// The folder of `store`, under `config_dir`.
pub fn store_dir(config_dir: &Path, store: Store) -> PathBuf {
    config_dir.join(store.name())
}

/// The path to open for `handle` with the stores under `config_dir`: a bare
/// name found in `store` is that file; anything else is the path it already
/// was (a path given on the machine or in `config.yaml`, or a bare name
/// relative to the working directory, as before the stores).
pub fn locate_in(config_dir: Option<&Path>, store: Store, handle: &str) -> PathBuf {
    if let (Some(dir), Some(name)) = (config_dir, store_name(handle)) {
        let stored = store_dir(dir, store).join(name);
        if stored.is_file() {
            return stored;
        }
    }
    PathBuf::from(handle)
}

/// Whether `handle` names a file `store` holds now, under `config_dir`: a
/// name the store takes ([`is_store_name`]) whose entry is a regular file, or
/// a link to one in that same store. What a client on another machine may
/// select (`remote_policy`): a name missing from the store would be taken
/// against the working directory by [`locate_in`] (as a local name from the
/// command line or `config.yaml` still is), and a link may lead anywhere.
pub fn holds(config_dir: Option<&Path>, store: Store, handle: &str) -> bool {
    let (Some(dir), true) = (config_dir, is_store_name(store, handle)) else {
        return false;
    };
    let Some(name) = store_name(handle) else {
        return false;
    };
    let folder = store_dir(dir, store);
    held_size(&folder, &folder.join(name)).is_some()
}

/// The size of the file `entry` in the store `folder` is, when the store
/// holds it: a regular file, or a link to a regular file in that same
/// folder (its target's size). `None` for anything else: a folder, a broken
/// link, a link out of the store.
fn held_size(folder: &Path, entry: &Path) -> Option<u64> {
    let meta = std::fs::symlink_metadata(entry).ok()?;
    if meta.file_type().is_symlink() {
        let target = std::fs::canonicalize(entry).ok()?;
        let folder = std::fs::canonicalize(folder).ok()?;
        if target.parent() != Some(folder.as_path()) {
            return None;
        }
        let meta = std::fs::metadata(&target).ok()?;
        return meta.is_file().then_some(meta.len());
    }
    meta.is_file().then_some(meta.len())
}

/// Whether `handle`, opened from `store` by an engine whose stores are under
/// `config_dir` ([`locate_in`]), reads the file now at `file`: that path, or
/// the same file reached another way (a link in the store to it, another
/// spelling of its path). What must be read again when `file` was replaced
/// under its name.
pub fn opens(config_dir: Option<&Path>, store: Store, handle: &str, file: &Path) -> bool {
    if handle.trim().is_empty() {
        return false;
    }
    let opened = locate_in(config_dir, store, handle);
    if opened == file {
        return true;
    }
    match (std::fs::canonicalize(&opened), std::fs::canonicalize(file)) {
        (Ok(opened), Ok(file)) => opened == file,
        // A drive that cannot say (some network or substituted ones): as
        // Windows compares names, regardless of case and separator.
        _ if cfg!(windows) => {
            let fold = |path: &Path| path.to_string_lossy().replace('/', "\\").to_lowercase();
            fold(&opened) == fold(file)
        }
        _ => false,
    }
}

/// The files of `store`, by name, with their sizes: what a client on another
/// machine may select ([`holds`]), links to a file of the store included,
/// with their target's size. Sorted; unreadable entries, sub-folders,
/// broken links and links out of the store are left out, and so are uploads
/// in progress.
pub fn list(config_dir: &Path, store: Store) -> Vec<(String, u64)> {
    let folder = store_dir(config_dir, store);
    let mut files: Vec<(String, u64)> = std::fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !is_store_name(store, &name) {
                return None;
            }
            Some((name, held_size(&folder, &entry.path())?))
        })
        .collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two engines of one process (a player with two sessions), each with
    /// its own config: each finds names in its own stores, whichever was
    /// made last, and a store root taken before the path is set follows it.
    #[test]
    fn two_engines_of_one_process_keep_their_own_stores() {
        let first = crate::test_support::fixture_control();
        let second = crate::test_support::fixture_control();
        let early = first.stores();
        // Absolute on every platform (`/srv/a` is not on Windows).
        let (a, b) = (
            std::env::temp_dir().join("a"),
            std::env::temp_dir().join("b"),
        );
        first.set_config_path(a.join("config.yaml"));
        second.set_config_path(b.join("config.yaml"));
        assert_eq!(early.dir().as_deref(), Some(a.as_path()));
        assert_eq!(first.stores().dir().as_deref(), Some(a.as_path()));
        assert_eq!(second.stores().dir().as_deref(), Some(b.as_path()));
    }

    /// An engine run from a config elsewhere keeps its stores there: a name
    /// selected is found next to that config, not in the default directory,
    /// and another engine's root in the same process does not move it.
    #[test]
    fn each_engine_s_stores_follow_its_own_config() {
        let dir = std::env::temp_dir().join(format!("store-root-{}", std::process::id()));
        let filters = store_dir(&dir, Store::Filters);
        std::fs::create_dir_all(&filters).unwrap();
        std::fs::write(filters.join("room.wav"), b"RIFF").unwrap();
        let path = std::sync::Arc::new(parking_lot::Mutex::new(Some(dir.join("config.yaml"))));
        let mine = StoreRoot::following(std::sync::Arc::clone(&path));
        let other = StoreRoot::following(std::sync::Arc::new(parking_lot::Mutex::new(Some(
            std::env::temp_dir().join("elsewhere").join("config.yaml"),
        ))));
        assert_eq!(mine.dir().as_deref(), Some(dir.as_path()));
        assert_eq!(other.dir(), Some(std::env::temp_dir().join("elsewhere")));
        assert_eq!(
            mine.locate(Store::Filters, "room.wav"),
            filters.join("room.wav")
        );
        // A relative name is made absolute where it is given, once.
        let control = crate::test_support::fixture_control();
        control.set_config_path(PathBuf::from("config.yaml"));
        let here = std::env::current_dir().unwrap();
        assert_eq!(control.config_path(), Some(here.join("config.yaml")));
        assert_eq!(control.stores().dir().as_deref(), Some(here.as_path()));
        // No config: the default directory.
        assert_eq!(StoreRoot::default().dir(), config_dir());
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

    /// A store holds a name when its entry is a file there, or a link to
    /// one of the same store: not a missing name (which a local client's
    /// name still finds in the working directory), not a link out, not a
    /// folder, not another store's file.
    #[test]
    fn a_store_holds_its_own_files_only() {
        let dir = TestDir::new("holds");
        let store = store_dir(dir.path(), Store::Filters);
        std::fs::create_dir_all(store.join("folder.wav")).unwrap();
        std::fs::write(store.join("real.wav"), b"x").unwrap();
        let root = Some(dir.path());
        assert!(holds(root, Store::Filters, "real.wav"));
        assert!(!holds(root, Store::Filters, "missing.wav"));
        assert!(!holds(root, Store::Filters, "folder.wav"));
        assert!(!holds(root, Store::Clips, "real.wav"));
        assert!(!holds(root, Store::Filters, "../real.wav"));
        assert!(!holds(None, Store::Filters, "real.wav"));
        #[cfg(unix)]
        {
            let outside = dir.path().join("secret.wav");
            std::fs::write(&outside, b"x").unwrap();
            std::os::unix::fs::symlink(&outside, store.join("out.wav")).unwrap();
            std::os::unix::fs::symlink(store.join("real.wav"), store.join("alias.wav")).unwrap();
            assert!(!holds(root, Store::Filters, "out.wav"));
            assert!(holds(root, Store::Filters, "alias.wav"));
        }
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

    /// A link to a file of the store is listed under its own name, with
    /// its target's size, as it may be selected ([`holds`]); a broken link,
    /// a link out of the store and a link to a folder are not.
    #[cfg(unix)]
    #[test]
    fn a_listing_holds_the_links_a_client_may_select() {
        let dir = TestDir::new("list-links");
        for store in [Store::Hrtf, Store::Filters, Store::Clips] {
            let folder = store_dir(dir.path(), store);
            std::fs::create_dir_all(folder.join("sub")).unwrap();
            let ext = store.extensions()[0];
            let name = |stem: &str| format!("{stem}.{ext}");
            std::fs::write(folder.join(name("v1")), b"123").unwrap();
            let outside = dir.path().join(name("outside"));
            std::fs::write(&outside, b"12345").unwrap();
            let link = |target: &Path, stem: &str| {
                std::os::unix::fs::symlink(target, folder.join(name(stem))).unwrap()
            };
            link(&folder.join(name("v1")), "current");
            link(Path::new(&name("v1")), "relative");
            link(&folder.join(name("gone")), "broken");
            link(&outside, "out");
            link(&folder.join("sub"), "folder");
            let listed = list(dir.path(), store);
            assert_eq!(
                listed,
                vec![(name("current"), 3), (name("relative"), 3), (name("v1"), 3)],
                "{store:?}"
            );
            for (listed, _) in &listed {
                assert!(holds(Some(dir.path()), store, listed), "{listed}");
            }
            for refused in ["broken", "out", "folder"] {
                assert!(!holds(Some(dir.path()), store, &name(refused)), "{refused}");
            }
        }
    }

    /// What reads a replaced file: its path, its store name, a link to it;
    /// not another file, nor a link that led to it before.
    #[test]
    fn a_replaced_file_is_found_under_every_name_that_reads_it() {
        let dir = TestDir::new("opens");
        let folder = store_dir(dir.path(), Store::Hrtf);
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("v1.sofa");
        std::fs::write(&file, b"1").unwrap();
        std::fs::write(folder.join("v2.sofa"), b"2").unwrap();
        let root = Some(dir.path());
        assert!(opens(root, Store::Hrtf, "v1.sofa", &file));
        assert!(opens(root, Store::Hrtf, file.to_str().unwrap(), &file));
        assert!(!opens(root, Store::Hrtf, "v2.sofa", &file));
        assert!(!opens(root, Store::Hrtf, "", &file));
        assert!(!opens(None, Store::Hrtf, "v1.sofa", &file));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&file, folder.join("current.sofa")).unwrap();
            assert!(opens(root, Store::Hrtf, "current.sofa", &file));
            assert!(!opens(
                root,
                Store::Hrtf,
                "current.sofa",
                &folder.join("v2.sofa")
            ));
        }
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
