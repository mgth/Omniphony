//! Process-wide shutdown request: Ctrl-C / SIGINT / SIGTERM, stdin EOF (the
//! engine keeps the write end of the child's stdin, so its death closes it),
//! or a dead stdout. The sources poll it at least every few hundred ms.
//!
//! The request is also bounded: a source can be stuck inside a backend call
//! that never returns (e.g. Bluetooth adapter setup against a D-Bus peer that
//! accepted the connection but never answers), and in stdio mode, once the
//! engine is gone, nothing else would kill us. So the first request arms a
//! timer that hard-exits the process if the orderly shutdown (BLE disconnect,
//! socket release) has not finished within the grace period.

use std::io::Read as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tracing::{debug, warn};

#[derive(Clone, Default)]
pub struct Shutdown {
    flag: Arc<AtomicBool>,
    /// When set, the first request starts a timer that exits the process
    /// after this long.
    exit_grace: Option<Duration>,
}

impl Shutdown {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bound the shutdown: once requested, the process exits (code 0) after
    /// `grace` even if the main loop is still blocked. Call before cloning.
    pub fn with_exit_deadline(mut self, grace: Duration) -> Self {
        self.exit_grace = Some(grace);
        self
    }

    pub fn request(&self) {
        let first = !self.flag.swap(true, Ordering::Relaxed);
        if first && let Some(grace) = self.exit_grace {
            arm_exit_timer(grace);
        }
    }

    pub fn requested(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// Request shutdown on Ctrl-C, SIGINT and SIGTERM (console close on
    /// Windows).
    pub fn install_signal_handler(&self) {
        let me = self.clone();
        if let Err(e) = ctrlc::set_handler(move || me.request()) {
            warn!("cannot install the signal handler: {e}");
        }
    }

    /// Background thread: drain stdin and request shutdown when it reaches
    /// EOF (or fails). Input lines are ignored.
    pub fn watch_stdin_eof(&self) {
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("stdin-eof".into())
            .spawn(move || {
                let mut stdin = std::io::stdin().lock();
                let mut buf = [0_u8; 256];
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            debug!("stdin read failed: {e}");
                            break;
                        }
                    }
                }
                // Arm the deadline first: a log line can block on a full
                // stderr pipe.
                me.request();
                debug!("stdin closed — shutting down");
            });
        if let Err(e) = spawned {
            warn!("cannot watch stdin: {e}");
        }
    }
}

impl Shutdown {
    /// Background thread: request shutdown as soon as the reader of stdout
    /// (a pipe or socket) is gone, not only at the next write — an idle
    /// source may never write again, and would keep its device or port.
    ///
    /// Unix only, through `poll`, which reports the closed peer as an error or
    /// hang-up on the write end. On Windows an anonymous pipe has no such
    /// signal; there the engine closing stdin (it closes both when it lets the
    /// helper go) remains the way out.
    #[cfg(unix)]
    pub fn watch_stdout_closed(&self) {
        // SAFETY: `fstat` fills a zeroed, owned `stat` for fd 1.
        let kind = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(libc::STDOUT_FILENO, &mut st) != 0 {
                return;
            }
            st.st_mode & libc::S_IFMT
        };
        if kind != libc::S_IFIFO && kind != libc::S_IFSOCK {
            return; // a terminal or a file has no reader to lose
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("stdout-closed".into())
            .spawn(move || {
                loop {
                    let mut fd = libc::pollfd {
                        fd: libc::STDOUT_FILENO,
                        events: 0,
                        revents: 0,
                    };
                    // SAFETY: one valid pollfd; no events requested, so only
                    // POLLERR / POLLHUP / POLLNVAL can wake it.
                    let n = unsafe { libc::poll(&mut fd, 1, -1) };
                    if n < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        return;
                    }
                    if fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                        break;
                    }
                }
                // Arm the deadline first: a log line can block on stderr.
                me.request();
                debug!("stdout closed — shutting down");
            });
        if let Err(e) = spawned {
            warn!("cannot watch stdout: {e}");
        }
    }

    #[cfg(not(unix))]
    pub fn watch_stdout_closed(&self) {}
}

/// Exit the process after `grace` unless `main` returns first. A requested
/// shutdown is a success, so the code is 0 either way.
///
/// The deadline writes nothing and calls no exit handler: a log line, or
/// `std::process::exit`'s flush of stdout, can block on a full pipe and
/// keep the device or port held — the very thing the deadline is for.
fn arm_exit_timer(grace: Duration) {
    let spawned = std::thread::Builder::new()
        .name("shutdown-deadline".into())
        .spawn(move || {
            std::thread::sleep(grace);
            exit_now();
        });
    if let Err(e) = spawned {
        // Without the timer we can still exit through the normal path.
        warn!("cannot arm the shutdown deadline: {e}");
    }
}

/// Terminate the process at once with code 0: no destructors, no exit
/// handlers, no stdio flush.
fn exit_now() -> ! {
    #[cfg(unix)]
    // SAFETY: `_exit` only ends the process; it touches no Rust state.
    unsafe {
        libc::_exit(0)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: terminating the current process with a pseudo-handle.
        unsafe {
            TerminateProcess(GetCurrentProcess(), 0);
        }
        // TerminateProcess on the current process does not return.
        std::process::abort()
    }
}
