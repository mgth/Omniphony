//! Reading a whole file whose path a user or a client chose: a regular file
//! only, and never more than a bound.
//!
//! `std::fs::read` on a character device (`/dev/zero`) or a FIFO never
//! returns, and a size check through `metadata` reads 0 for them; a file
//! that grows between the check and the read goes past it too. So the type
//! is asked of the open file, and the read itself stops at the bound.

use std::io::{self, Read};
use std::path::Path;

/// The bytes of the regular file at `path`, refused when it holds more than
/// `max` bytes. Errors: `InvalidInput` for anything but a regular file (a
/// device, a FIFO, a folder), `InvalidData` for a file over the bound.
pub fn read(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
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
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(too_large(max));
    }
    Ok(bytes)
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

    #[test]
    fn a_folder_is_refused() {
        let err = read(&std::env::temp_dir(), 1 << 20).expect_err("a folder was read");
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied
            ),
            "{err}"
        );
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
