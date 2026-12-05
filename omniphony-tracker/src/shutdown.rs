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

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tracing::{debug, warn};

#[derive(Clone, Default)]
pub struct Shutdown {
    flag: Arc<AtomicBool>,
    /// The shutdown is a failure's: the process exits non-zero.
    failed: Arc<AtomicBool>,
    /// When set, the first request starts a timer that exits the process
    /// after this long.
    exit_grace: Option<Duration>,
}

impl Shutdown {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bound the shutdown: once requested, the process exits after `grace`
    /// even if the main loop is still blocked (code 0, or a failure's after
    /// [`fail`](Self::fail)). Call before cloning.
    pub fn with_exit_deadline(mut self, grace: Duration) -> Self {
        self.exit_grace = Some(grace);
        self
    }

    pub fn request(&self) {
        let first = !self.flag.swap(true, Ordering::Relaxed);
        if first && let Some(grace) = self.exit_grace {
            arm_exit_timer(grace, Arc::clone(&self.failed));
        }
    }

    /// Request shutdown because the helper cannot do its job (its output
    /// cannot be written): the exit code is a failure's, by the normal path
    /// and by the deadline alike.
    pub fn fail(&self) {
        self.failed.store(true, Ordering::Relaxed);
        self.request();
    }

    /// Whether the shutdown requested is a failure's.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    pub fn requested(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// Request shutdown on Ctrl-C, SIGINT, SIGTERM and SIGHUP (console close
    /// on Windows).
    ///
    /// Unix: a signal the process started with ignored stays ignored, as a
    /// shell or `nohup` meant it (a background job ignores SIGINT, `nohup`
    /// SIGHUP, to survive the terminal); the handler would replace that. One
    /// the process started with blocked (a supervisor's thread mask, which
    /// `exec` keeps) is unblocked: the helper must hear the signals it says
    /// it exits on. Other blocked signals stay blocked.
    pub fn install_signal_handler(&self) {
        // The three are held back while the handler replaces their
        // dispositions and the ignored ones are put back: one that comes
        // meanwhile is delivered after, to the disposition it ends with
        // (an ignored one is dropped).
        #[cfg(unix)]
        let (held, ignored) = {
            // SAFETY: an empty set filled with valid signal numbers, and
            // this thread's mask changed (the previous one kept to restore).
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                let mut previous: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                for signal in HANDLED_SIGNALS {
                    libc::sigaddset(&mut set, signal);
                }
                libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut previous);
                let ignored: Vec<libc::c_int> = HANDLED_SIGNALS
                    .into_iter()
                    .filter(|&signal| inherited_ignored(signal))
                    .collect();
                (previous, ignored)
            }
        };
        let me = self.clone();
        if let Err(e) = ctrlc::set_handler(move || me.request()) {
            warn!("cannot install the signal handler: {e}");
        }
        #[cfg(unix)]
        // SAFETY: sets dispositions back to "ignore", then restores this
        // thread's previous mask without the handled signals.
        unsafe {
            for signal in ignored {
                libc::signal(signal, libc::SIG_IGN);
            }
            let mut mask = held;
            for signal in HANDLED_SIGNALS {
                libc::sigdelset(&mut mask, signal);
            }
            libc::pthread_sigmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
        }
    }

    /// Background thread: drain stdin and request shutdown when it reaches
    /// EOF (or fails). Input lines are ignored. An empty nonblocking pipe
    /// (the supervisor still holds its write end) is waited on: it is not
    /// an end.
    pub fn watch_stdin_eof(&self) {
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("stdin-eof".into())
            .spawn(move || {
                let mut buf = [0_u8; 256];
                loop {
                    match crate::pipe::read_stdin(&mut buf) {
                        Ok(0) => break,
                        Ok(_) => {}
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
    /// Unix: `poll` reports the closed peer as an error or hang-up on the
    /// write end. Linux raises `POLLERR` there with no event requested. XNU
    /// (macOS) registers no filter for an empty event mask, so `POLLIN` is
    /// asked for: on a pipe's write end its read filter fires only with the
    /// peer's EOF (`POLLHUP`), as nothing is ever read from that end.
    ///
    /// A socket whose peer only half-closes it (a TCP FIN, `CLOSE_WAIT`)
    /// raises none of these: it is not taken for the end, the next failed
    /// write is. stdin's EOF is the lifetime signal the contract guarantees
    /// (README, "Lifetime").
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
                const EVENTS: libc::c_short = if cfg!(target_os = "macos") {
                    libc::POLLIN
                } else {
                    0
                };
                loop {
                    let mut fd = libc::pollfd {
                        fd: libc::STDOUT_FILENO,
                        events: EVENTS,
                        revents: 0,
                    };
                    // SAFETY: one valid pollfd; only POLLERR / POLLHUP /
                    // POLLNVAL (and, on macOS, POLLIN) can wake it.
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
                    // Readable without a hang-up: a socket whose peer sent
                    // something. Not a closure; do not spin on it.
                    std::thread::sleep(Duration::from_millis(100));
                }
                // Arm the deadline first: a log line can block on stderr.
                me.request();
                debug!("stdout closed — shutting down");
            });
        if let Err(e) = spawned {
            warn!("cannot watch stdout: {e}");
        }
    }

    /// Windows: an anonymous pipe is a named pipe whose write end reports the
    /// read end's departure as its state (`FILE_PIPE_CLOSING_STATE`), queried
    /// every [`STDOUT_POLL`].
    #[cfg(windows)]
    pub fn watch_stdout_closed(&self) {
        use windows_sys::Wdk::Storage::FileSystem::{
            FILE_PIPE_CLOSING_STATE, FILE_PIPE_DISCONNECTED_STATE, FILE_PIPE_LOCAL_INFORMATION,
            FilePipeLocalInformation, NtQueryInformationFile,
        };
        use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_OUTPUT_HANDLE};
        use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

        // The handle value, as an integer so the thread can own it.
        // SAFETY: plain queries of this process's standard output handle.
        let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) } as usize;
        if handle == 0
            || handle == usize::MAX
            || unsafe { GetFileType(handle as _) } != FILE_TYPE_PIPE
        {
            return; // a console or a file has no reader to lose
        }
        // The pipe's state; `None` if it cannot be read.
        let state = move || {
            // SAFETY: zeroed out-structs of the documented sizes for one
            // query of a valid pipe handle (kept open by the process).
            unsafe {
                let mut iosb: IO_STATUS_BLOCK = std::mem::zeroed();
                let mut info: FILE_PIPE_LOCAL_INFORMATION = std::mem::zeroed();
                let status = NtQueryInformationFile(
                    handle as _,
                    &mut iosb,
                    (&mut info as *mut FILE_PIPE_LOCAL_INFORMATION).cast(),
                    std::mem::size_of::<FILE_PIPE_LOCAL_INFORMATION>() as u32,
                    FilePipeLocalInformation,
                );
                (status >= 0).then_some(info.NamedPipeState)
            }
        };
        if state().is_none() {
            debug!("stdout pipe state is not readable: not watched");
            return;
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("stdout-closed".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(STDOUT_POLL);
                    match state() {
                        Some(FILE_PIPE_CLOSING_STATE | FILE_PIPE_DISCONNECTED_STATE) | None => {
                            break;
                        }
                        Some(_) => {}
                    }
                }
                me.request();
                debug!("stdout closed — shutting down");
            });
        if let Err(e) = spawned {
            warn!("cannot watch stdout: {e}");
        }
    }

    #[cfg(not(any(unix, windows)))]
    pub fn watch_stdout_closed(&self) {}
}

/// The signals `ctrlc` (with its `termination` feature) handles on Unix.
#[cfg(unix)]
const HANDLED_SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// Whether `signal`'s disposition is "ignore".
#[cfg(unix)]
fn inherited_ignored(signal: libc::c_int) -> bool {
    // SAFETY: reads the disposition into a zeroed, owned `sigaction`;
    // nothing is changed (no new action).
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

/// How often the Windows watcher reads the stdout pipe's state.
#[cfg(windows)]
const STDOUT_POLL: Duration = Duration::from_millis(250);

/// Exit the process after `grace` unless `main` returns first. A requested
/// shutdown is a success (code 0) unless it was a failure's (`failed`, read
/// when the deadline comes).
///
/// The deadline writes nothing and calls no exit handler: a log line, or
/// `std::process::exit`'s flush of stdout, can block on a full pipe and
/// keep the device or port held — the very thing the deadline is for.
fn arm_exit_timer(grace: Duration, failed: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new()
        .name("shutdown-deadline".into())
        .spawn(move || {
            std::thread::sleep(grace);
            exit_now(i32::from(failed.load(Ordering::Relaxed)));
        });
    if let Err(e) = spawned {
        // Without the timer we can still exit through the normal path.
        warn!("cannot arm the shutdown deadline: {e}");
    }
}

/// Terminate the process at once with `code`: no destructors, no exit
/// handlers, no stdio flush.
fn exit_now(code: i32) -> ! {
    #[cfg(unix)]
    // SAFETY: `_exit` only ends the process; it touches no Rust state.
    unsafe {
        libc::_exit(code)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: terminating the current process with a pseudo-handle.
        unsafe {
            TerminateProcess(GetCurrentProcess(), code as u32);
        }
        // TerminateProcess on the current process does not return.
        std::process::abort()
    }
}
