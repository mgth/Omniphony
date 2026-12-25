//! Reading a whole file whose path a user or a client chose: a regular file
//! only, and never more than a bound.
//!
//! `std::fs::read` on a character device (`/dev/zero`) or a FIFO never
//! returns, and a size check through `metadata` reads 0 for them; a file
//! that grows between the check and the read goes past it too. So the type
//! is asked of the open file, and the read itself stops at the bound.
//!
//! The open must not wait either: on Unix, opening a FIFO for reading blocks
//! until a writer comes, which for a path in `config.yaml` is a start that
//! never ends. So the file is opened without blocking, and its type is known
//! before anything could wait.

use std::io::{self, Read};
use std::path::Path;

/// The bytes of the regular file at `path`, refused when it holds more than
/// `max` bytes. Errors: `InvalidInput` for anything but a regular file (a
/// device, a FIFO, a folder), `InvalidData` for a file over the bound,
/// `OutOfMemory` for one within it that there is no room for.
pub fn read(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let file = match open_without_waiting(path) {
        Ok(file) => file,
        // Windows does not open a folder as a file at all, and says so in
        // more than one way: name the reason as everywhere else.
        Err(_) if path.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > max {
        return Err(too_large(max));
    }
    let mut bytes = Vec::new();
    usize::try_from(meta.len())
        .ok()
        .and_then(|len| bytes.try_reserve_exact(len).ok())
        .ok_or(io::ErrorKind::OutOfMemory)?;
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(too_large(max));
    }
    Ok(bytes)
}

/// Open `path` for reading without waiting on it. `O_NONBLOCK` returns at
/// once from a FIFO nobody writes to (and from a device that would wait for
/// its line), and changes nothing for a regular file, the only kind read
/// afterwards; `O_NOCTTY` keeps a terminal from becoming this process's.
fn open_without_waiting(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    options.open(path)
}

/// [`read`], as UTF-8 text (`InvalidData` when it is not).
pub fn read_to_string(path: &Path, max: u64) -> io::Result<String> {
    String::from_utf8(read(path, max)?).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )
    })
}

fn too_large(max: u64) -> io::Error {
    let bound = if max >= 1 << 20 {
        format!("{} MiB", max >> 20)
    } else {
        format!("{max} bytes")
    };
    io::Error::new(io::ErrorKind::InvalidData, format!("larger than {bound}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_device_is_refused_unread() {
        let err = read(Path::new("/dev/zero"), 1 << 20).expect_err("/dev/zero was read");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    }

    /// A FIFO with no writer: a blocking open would wait for one, for ever.
    #[cfg(unix)]
    #[test]
    fn a_fifo_nobody_writes_to_is_refused_at_once() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("bounded-read-fifo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("filter.wav");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);

        let (tx, rx) = std::sync::mpsc::channel();
        let path = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read(&path, 1 << 20));
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        if result.is_err() {
            // Let the stuck reader go before failing.
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        let err = result
            .expect("the open waited for a writer")
            .expect_err("a FIFO was read");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_folder_is_refused() {
        let err = read(&std::env::temp_dir(), 1 << 20).expect_err("a folder was read");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    }

    #[test]
    fn the_bound_is_kept_and_a_file_within_it_is_read() {
        let dir = std::env::temp_dir().join(format!("bounded-read-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.txt");
        std::fs::write(&path, "0123456789").unwrap();
        assert_eq!(read_to_string(&path, 10).unwrap(), "0123456789");
        let err = read(&path, 9).expect_err("a file over the bound was read");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("9 bytes"), "{err}");
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert_eq!(
            read_to_string(&path, 10).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
