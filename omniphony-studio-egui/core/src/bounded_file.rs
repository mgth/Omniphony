//! Reading a file the user names, the way the engine reads its own: a
//! regular file only, no larger than its kind allows, read no further than
//! that.
//!
//! A path picked in a dialog, typed into a field or found in a folder can
//! name anything: a FIFO (`mkfifo layout.json`) would hold the reading thread
//! until a writer connects, a device or `/proc` entry may never end, and a
//! file of many gigabytes would be read whole into memory before any check.
//! The file is therefore opened without waiting on a pipe, its type and size
//! are taken from the open handle (not from the path, which may change in
//! between), and the read stops one byte past the limit, so a file that grows
//! after the check is still refused rather than read whole.
//!
//! A symbolic link to a regular file is followed and read like that file: the
//! user may keep layouts or SOFA sets anywhere and link them.

use std::fs::File;
use std::io::Read;
use std::path::Path;

/// What a file is read as, which sets the largest size it may have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// A speaker layout (JSON or YAML). The largest shipped layout is a few
    /// kilobytes; the limit leaves room for thousands of speakers.
    Layout,
    /// A SOFA HRTF set. The engine takes uploads up to the same size.
    Sofa,
    /// The JSON metadata sidecar Studio writes next to a cached SOFA set:
    /// three short strings.
    SofaMeta,
    /// A font the user names (`--cjk-font`). Large CJK collections are
    /// around 20 to 30 MB.
    Font,
    /// The listener head model the user names (`--head-model`, a binary
    /// glTF). The shipped one is about 1.3 MB.
    HeadModel,
}

impl FileKind {
    /// The largest file of this kind that is read, in bytes.
    pub const fn max_bytes(self) -> u64 {
        match self {
            Self::Layout => 4 << 20,
            Self::Sofa => 1 << 30,
            Self::SofaMeta => 64 << 10,
            Self::Font => 64 << 20,
            Self::HeadModel => 64 << 20,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Layout => "layout",
            Self::Sofa => "SOFA",
            Self::SofaMeta => "SOFA metadata",
            Self::Font => "font",
            Self::HeadModel => "head model",
        }
    }
}

/// Open `path` for reading if it is a regular file of at most
/// `kind.max_bytes()`, and return it with its size. Anything else (a FIFO, a
/// socket, a device, a directory, a larger file) is refused with an error
/// that names the path and the reason, without blocking.
pub fn open(path: &Path, kind: FileKind) -> Result<(File, u64), String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Opening a FIFO for reading waits for a writer; with O_NONBLOCK it
    // returns at once, and the type check below refuses it. A regular file
    // ignores the flag.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let len = meta.len();
    check_size(path, kind, len)?;
    Ok((file, len))
}

/// Read the whole of `path`, a regular file of at most `kind.max_bytes()`.
pub fn read(path: &Path, kind: FileKind) -> Result<Vec<u8>, String> {
    let (file, len) = open(path, kind)?;
    let max = kind.max_bytes();
    let mut data = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    // One byte past the limit: a file that grew since `open` is refused, not
    // read whole.
    file.take(max + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    check_size(path, kind, data.len() as u64)?;
    Ok(data)
}

/// [`read`], as UTF-8 text.
pub fn read_to_string(path: &Path, kind: FileKind) -> Result<String, String> {
    String::from_utf8(read(path, kind)?).map_err(|_| format!("{}: not UTF-8 text", path.display()))
}

/// Copy `src`, a regular file of at most `kind.max_bytes()`, to `dest`.
///
/// Written to a temporary file next to `dest`, then renamed over it: `dest`
/// is never opened, so a FIFO or a link left at that name is replaced, not
/// written through, and a refused or failed copy leaves `dest` as it was.
pub fn copy(src: &Path, kind: FileKind, dest: &Path) -> Result<u64, String> {
    let (file, _) = open(src, kind)?;
    // The copy keeps the source's mode, as `fs::copy` does: a temporary file
    // is created 0600, which an engine running under another account on this
    // machine could not read once the set is handed to it by path.
    #[cfg(unix)]
    let permissions = file
        .metadata()
        .map_err(|e| format!("{}: {e}", src.display()))?
        .permissions();
    let dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| format!("create a file in {}: {e}", dir.display()))?;
    let copied = std::io::copy(&mut file.take(kind.max_bytes() + 1), &mut tmp)
        .map_err(|e| format!("copy {}: {e}", src.display()))?;
    check_size(src, kind, copied)?;
    #[cfg(unix)]
    tmp.as_file()
        .set_permissions(permissions)
        .map_err(|e| format!("write {}: {e}", dest.display()))?;
    tmp.persist(dest)
        .map_err(|e| format!("write {}: {}", dest.display(), e.error))?;
    Ok(copied)
}

/// Replace `dest` with `data`, through a temporary file renamed over it, so
/// whatever sits at `dest` (a FIFO, a link) is never opened.
pub fn write_replacing(dest: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| format!("create a file in {}: {e}", dir.display()))?;
    tmp.write_all(data)
        .map_err(|e| format!("write {}: {e}", dest.display()))?;
    tmp.persist(dest)
        .map_err(|e| format!("write {}: {}", dest.display(), e.error))?;
    Ok(())
}

fn check_size(path: &Path, kind: FileKind, len: u64) -> Result<(), String> {
    let max = kind.max_bytes();
    if len > max {
        return Err(format!(
            "{}: {} file too large ({len} bytes, the limit is {max})",
            path.display(),
            kind.label()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.json");
        std::fs::write(&path, b"{\"name\":\"x\"}").unwrap();
        assert_eq!(
            read_to_string(&path, FileKind::Layout).unwrap(),
            "{\"name\":\"x\"}"
        );
    }

    #[test]
    fn refuses_a_file_over_its_kinds_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.sofa.meta.json");
        // Sparse: the size is what is checked, nothing is written.
        let file = File::create(&path).unwrap();
        file.set_len(FileKind::SofaMeta.max_bytes() + 1).unwrap();
        drop(file);
        let err = read(&path, FileKind::SofaMeta).unwrap_err();
        assert!(err.contains("too large"), "{err}");
        // At the limit exactly, it is read.
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(FileKind::SofaMeta.max_bytes())
            .unwrap();
        assert_eq!(
            read(&path, FileKind::SofaMeta).unwrap().len() as u64,
            FileKind::SofaMeta.max_bytes()
        );
    }

    #[test]
    fn refuses_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let err = read(dir.path(), FileKind::Layout).unwrap_err();
        assert!(
            err.contains("not a regular file") || err.starts_with("open "),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_fifo_without_waiting_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.json");
        mkfifo(&path);
        let reader_path = path.clone();
        let err =
            within_seconds(move || read_to_string(&reader_path, FileKind::Layout)).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn copy_refuses_an_oversize_source_and_leaves_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("big.json");
        File::create(&src)
            .unwrap()
            .set_len(FileKind::Layout.max_bytes() + 1)
            .unwrap();
        let dest = dir.path().join("copy.json");
        std::fs::write(&dest, b"before").unwrap();
        let err = copy(&src, FileKind::Layout, &dest).unwrap_err();
        assert!(err.contains("too large"), "{err}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"before");

        std::fs::write(&src, b"small").unwrap();
        assert_eq!(copy(&src, FileKind::Layout, &dest).unwrap(), 5);
        assert_eq!(std::fs::read(&dest).unwrap(), b"small");
    }

    /// A copy keeps the source's mode, so an engine under another account
    /// can read a set imported into the cache as it could read the source.
    #[cfg(unix)]
    #[test]
    fn copy_keeps_the_sources_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("set.sofa");
        std::fs::write(&src, b"data").unwrap();
        for mode in [0o644, 0o600] {
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(mode)).unwrap();
            let dest = dir.path().join(format!("copy-{mode:o}.sofa"));
            copy(&src, FileKind::Sofa, &dest).unwrap();
            let copied = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(copied, mode, "{mode:o}");
        }
    }

    #[cfg(unix)]
    fn mkfifo(path: &Path) {
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path; mkfifo only creates the node.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    }

    /// Runs `f` on a thread so that a regression that blocks fails the test
    /// instead of hanging it.
    #[cfg(unix)]
    fn within_seconds<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("must not wait on a FIFO")
    }

    #[cfg(unix)]
    #[test]
    fn writes_over_a_fifo_without_opening_it() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("x.sofa.meta.json");
        mkfifo(&dest);
        let dest2 = dest.clone();
        within_seconds(move || write_replacing(&dest2, b"{}")).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"{}");
    }

    #[cfg(unix)]
    #[test]
    fn follows_a_symlink_to_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.yaml");
        std::fs::write(&target, b"name: linked\n").unwrap();
        let link = dir.path().join("link.yaml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            read_to_string(&link, FileKind::Layout).unwrap(),
            "name: linked\n"
        );
    }
}
