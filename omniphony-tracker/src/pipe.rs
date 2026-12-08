//! Standard streams that may be nonblocking pipes: waiting on them, and
//! writing a whole line whatever the pipe takes at a time.
//!
//! A supervisor may hand the helper pipes it set nonblocking (the flag is
//! the open file's, shared by both processes). An empty one then answers a
//! read, and a full one a write, with `WouldBlock`: neither is the end of
//! the stream.
//!
//! Unix only. A Windows pipe in `PIPE_NOWAIT` mode reports an empty read as
//! a closed pipe, which `std` turns into an end of file before this module
//! sees it: such pipes are not supported there (README).

use std::io;
use std::time::Duration;

/// How long one wait lasts at most: its caller looks again, so a condition
/// the wait cannot report (elsewhere than Unix) is still noticed.
const WAIT: Duration = Duration::from_millis(100);

/// Wait until standard input can be read (data, end of file or an error), at
/// most [`WAIT`].
pub fn wait_stdin_readable() {
    #[cfg(unix)]
    wait_fd(libc::STDIN_FILENO, libc::POLLIN);
    #[cfg(not(unix))]
    std::thread::sleep(WAIT);
}

#[cfg(unix)]
fn wait_fd(fd: libc::c_int, events: libc::c_short) {
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: one valid pollfd. An error (a signal) only ends the wait
    // early: the caller tries its read or write again either way.
    unsafe { libc::poll(&mut poll, 1, WAIT.as_millis() as libc::c_int) };
}

/// Whether a write failed because nobody reads the stream any more, as
/// opposed to a stream that cannot take the data (a full disk, a device
/// that refuses writes).
pub fn reader_is_gone(error: &io::Error) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, NotConnected};
    // The last three: a socket for standard output, whose peer left.
    matches!(
        error.kind(),
        BrokenPipe | ConnectionReset | ConnectionAborted | NotConnected
    ) || windows_pipe_reader_gone(error)
}

/// Windows: the codes a pipe write gets once its reader is gone. `std`
/// reads the first two as `BrokenPipe`; the third (a named pipe whose
/// server end disconnected) it leaves uncategorised.
#[cfg(windows)]
fn windows_pipe_reader_gone(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED,
    };
    error.raw_os_error().is_some_and(|code| {
        [ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED]
            .into_iter()
            .any(|gone| i64::from(code) == i64::from(gone))
    })
}

#[cfg(not(windows))]
fn windows_pipe_reader_gone(_error: &io::Error) -> bool {
    false
}

#[cfg(all(test, windows))]
mod tests {
    use super::reader_is_gone;
    use std::io;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_DISK_FULL, ERROR_NO_DATA,
        ERROR_PIPE_NOT_CONNECTED,
    };

    /// Every way a Windows pipe write says its reader left is a departure
    /// (an orderly end); a write that cannot be done is not.
    #[test]
    fn a_disconnected_pipe_is_a_reader_gone() {
        for gone in [ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED] {
            assert!(
                reader_is_gone(&io::Error::from_raw_os_error(gone as i32)),
                "{gone}"
            );
        }
        for failure in [ERROR_DISK_FULL, ERROR_ACCESS_DENIED] {
            assert!(
                !reader_is_gone(&io::Error::from_raw_os_error(failure as i32)),
                "{failure}"
            );
        }
    }
}

/// Which standard stream to write.
#[derive(Clone, Copy)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// Write all of `bytes` to `stream`, each call taking up where the stream
/// stopped: a pipe that is full for now is waited for, and a write it took
/// part of is not started over. Returns an error only for a stream that
/// will not take the rest (its reader gone, or a permanent failure).
pub fn write_all(stream: Stream, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match write_some(stream, bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait_writable(stream),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// One unbuffered write: what the stream took is known exactly.
#[cfg(unix)]
fn write_some(stream: Stream, bytes: &[u8]) -> io::Result<usize> {
    // SAFETY: a valid buffer of the given length, for one of the process's
    // standard descriptors.
    let written = unsafe { libc::write(fd(stream), bytes.as_ptr().cast(), bytes.len()) };
    if written < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(written as usize)
    }
}

#[cfg(unix)]
fn fd(stream: Stream) -> libc::c_int {
    match stream {
        Stream::Stdout => libc::STDOUT_FILENO,
        Stream::Stderr => libc::STDERR_FILENO,
    }
}

#[cfg(unix)]
fn wait_writable(stream: Stream) {
    wait_fd(fd(stream), libc::POLLOUT);
}

/// Standard error is unbuffered; standard output is flushed after each
/// write, so what `write` reports taken has left the process.
#[cfg(not(unix))]
fn write_some(stream: Stream, bytes: &[u8]) -> io::Result<usize> {
    use std::io::Write as _;
    match stream {
        Stream::Stdout => {
            let mut out = io::stdout().lock();
            let written = out.write(bytes)?;
            out.flush()?;
            Ok(written)
        }
        Stream::Stderr => io::stderr().write(bytes),
    }
}

#[cfg(not(unix))]
fn wait_writable(_stream: Stream) {
    std::thread::sleep(WAIT);
}

/// Read standard input (through its bounded buffer): `Ok(0)` is its end. An empty nonblocking pipe is waited for, not taken for an end.
pub fn read_stdin(buf: &mut [u8]) -> io::Result<usize> {
    use std::io::Read as _;
    loop {
        match io::stdin().lock().read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait_stdin_readable(),
            other => return other,
        }
    }
}
