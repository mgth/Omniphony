use std::io;

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::path::Path;

use anyhow::Result;

/// Refuse an input FIFO another user made, judged on the file actually
/// opened (`meta`, from the open descriptor: a path swapped in between is
/// not what is judged). The default input sits at a fixed path in `/tmp`,
/// so another account can make it first: whoever owns that FIFO can read
/// what the player writes to it, and feed the decoders. A FIFO of this user
/// or of root is used with the permissions it has; anything but a FIFO is
/// not this check's.
#[cfg(unix)]
pub fn check_input_fifo(meta: &std::fs::Metadata, path: &Path) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    if !meta.file_type().is_fifo() {
        return Ok(());
    }
    if let Some(reason) = crate::trust::foreign_owner(meta) {
        anyhow::bail!(
            "input pipe {} is {reason}: another account made it, and could read or \
             feed this renderer's input. Remove it, or choose another input path",
            path.display()
        );
    }
    Ok(())
}

/// Close an input FIFO an earlier release left open to every account.
///
/// Until 0.7.x the engine made its FIFO `0666`, and widened one it found.
/// Such a FIFO is this user's, so it passes [`check_input_fifo`], and would
/// keep letting any account read or feed the input: the `0600` a FIFO is
/// made with now only reaches a new one. A FIFO of this user in
/// exactly that mode is therefore narrowed to `0600`, on the descriptor
/// that was opened. Returns whether it was.
///
/// Any other mode is somebody's choice and is kept: a FIFO shared on purpose
/// with another account is shared through a group (`mkfifo -m 0620`, or
/// `0660`), never as `0666`, which cannot be told from the old default. A
/// FIFO of root is left to root.
#[cfg(unix)]
pub fn narrow_legacy_fifo(file: &File, path: &Path) -> Result<bool> {
    use std::os::unix::fs::FileTypeExt;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    if !meta.file_type().is_fifo() || meta.uid() != me || meta.mode() & 0o777 != 0o666 {
        return Ok(false);
    }
    // SAFETY: the descriptor is `file`'s, open for the call.
    if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
        anyhow::bail!(
            "input pipe {} is open to every account (mode 0666, as earlier releases made \
             it) and could not be made private: {}",
            path.display(),
            io::Error::last_os_error()
        );
    }
    log::warn!(
        "input pipe {} was open to every account (mode 0666, as earlier releases made it): \
         now private to this user (0600). To share it with a player under another account, \
         give it a group instead: chgrp <group> and chmod 0620",
        path.display()
    );
    Ok(true)
}

/// The input pipe's security descriptor, in SDDL: a protected DACL giving
/// SYSTEM, the administrators and the engine's own account (the owner)
/// full access, and nobody else anything — except, for the service, the
/// interactive users read and write: the player writing to the service's
/// input runs on the desktop, under another account. Remote clients are
/// refused separately (`PIPE_REJECT_REMOTE_CLIENTS`).
///
/// On a pipe, generic write carries `FILE_CREATE_PIPE_INSTANCE` (the same
/// bit as `FILE_APPEND_DATA`), and it cannot be left out of the grant: a
/// writer that opens the pipe as a file (`fopen`, as mpv's `--ao=pcm` does)
/// asks for generic write, and is refused when one of its bits is missing.
/// So the right to serve the service's pipe is withheld another way: its
/// pipe has a single instance ([`pipe_max_instances`]).
#[cfg(any(windows, test))]
fn pipe_sddl(service: bool) -> &'static str {
    if service {
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;GRGW;;;IU)"
    } else {
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)"
    }
}

/// How many instances the pipe may have, set by whoever creates it first.
/// The service's has one, its own: while it exists nobody can add a server
/// side to that name, whatever their access rights, and take the writers
/// (or their audio) meant for the service. A desktop engine keeps the
/// instances it always allowed: its DACL names nobody but its own account.
#[cfg(any(windows, test))]
fn pipe_max_instances(service: bool) -> u32 {
    const PIPE_UNLIMITED_INSTANCES: u32 = 255;
    if service { 1 } else { PIPE_UNLIMITED_INSTANCES }
}

/// One inbound, overlapped instance of the named pipe `wide_name` (UTF-16,
/// NUL-terminated), not connected yet.
#[cfg(windows)]
fn create_pipe_instance(wide_name: &[u16]) -> Result<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
    use windows::Win32::System::Pipes::{CreateNamedPipeW, NAMED_PIPE_MODE};
    use windows::core::BOOL;
    use windows::core::PCWSTR;

    // dwOpenMode = PIPE_ACCESS_INBOUND (0x1) | FILE_FLAG_OVERLAPPED (0x40000000)
    const PIPE_ACCESS_INBOUND_U32: u32 = 0x00000001;
    const FILE_FLAG_OVERLAPPED_U32: u32 = 0x40000000;
    const PIPE_TYPE_BYTE_U32: u32 = 0x00000000;
    const PIPE_WAIT_U32: u32 = 0x00000000;
    // A client on another machine (the pipe is reachable over SMB) is
    // refused by the kernel, whatever the DACL says.
    const PIPE_REJECT_REMOTE_CLIENTS_U32: u32 = 0x00000008;
    let service = crate::windows::running_as_service();

    // Who may open the pipe (`pipe_sddl`): never everyone, as the NULL DACL
    // it had did — any account, and any machine through SMB, could feed the
    // decoders this engine runs.
    let sddl: Vec<u16> = pipe_sddl(service)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut psd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            1, // SDDL_REVISION_1
            &mut psd,
            None,
        )
        .map_err(|e| {
            anyhow::anyhow!("ConvertStringSecurityDescriptorToSecurityDescriptorW: {e}")
        })?;
    }
    // The descriptor is the system's (LocalAlloc), freed once the pipe has it.
    struct LocalDescriptor(PSECURITY_DESCRIPTOR);
    impl Drop for LocalDescriptor {
        fn drop(&mut self) {
            unsafe {
                windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(
                    self.0.0,
                )));
            }
        }
    }
    let descriptor = LocalDescriptor(psd);
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: BOOL(0),
    };

    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide_name.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(PIPE_ACCESS_INBOUND_U32 | FILE_FLAG_OVERLAPPED_U32),
            NAMED_PIPE_MODE(PIPE_TYPE_BYTE_U32 | PIPE_WAIT_U32 | PIPE_REJECT_REMOTE_CLIENTS_U32),
            pipe_max_instances(service),
            65536,
            65536,
            0,
            Some(&sa),
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        return Err(anyhow::anyhow!(
            "Failed to create named pipe: {}",
            io::Error::last_os_error()
        ));
    }

    Ok(handle)
}

/// A named pipe served for one writer at a time, read with a timeout: what a
/// reader that must stay stoppable reads (the sync host's capture). The
/// instance outlives its writers: when one disconnects, the next is waited
/// for on the same handle.
///
/// One overlapped operation is pending at a time (the connect, or a read
/// into the buffer this owns), and [`read`](Self::read) only waits for it.
#[cfg(windows)]
pub struct NamedPipeSource {
    handle: windows::Win32::Foundation::HANDLE,
    event: windows::Win32::Foundation::HANDLE,
    /// Boxed: the kernel keeps its address while an operation is pending.
    overlapped: Box<windows::Win32::System::IO::OVERLAPPED>,
    buffer: Box<[u8]>,
    state: PipeState,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PipeState {
    /// No writer, and no connect pending.
    Idle,
    /// A connect is pending.
    Connecting,
    /// A writer is connected, and no read is pending.
    Connected,
    /// A read into `buffer` is pending.
    Reading,
}

// SAFETY: the handles are owned by this value alone, and Win32 handles may
// be used from any thread.
#[cfg(windows)]
unsafe impl Send for NamedPipeSource {}

#[cfg(windows)]
impl NamedPipeSource {
    const ERROR_IO_PENDING: u32 = 997;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const ERROR_NO_DATA: u32 = 232;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;

    /// Create the pipe `name` (`\\.\pipe\…`), with `chunk` bytes of read
    /// buffer. Writers can connect from then on.
    pub fn create(name: &str, chunk: usize) -> Result<Self> {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::System::Threading::CreateEventW;

        let wide: Vec<u16> = std::ffi::OsStr::new(name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = create_pipe_instance(&wide)?;
        // Manual-reset: it stays signaled until the next operation starts.
        let event = unsafe { CreateEventW(None, true, false, windows::core::PCWSTR::null()) }
            .map_err(|e| {
                unsafe {
                    let _ = windows::Win32::Foundation::CloseHandle(handle);
                }
                anyhow::anyhow!("CreateEventW: {e}")
            })?;
        Ok(Self {
            handle,
            event,
            // SAFETY: an all-zero OVERLAPPED is its initial state.
            overlapped: Box::new(unsafe { std::mem::zeroed() }),
            buffer: vec![0u8; chunk.max(1)].into_boxed_slice(),
            state: PipeState::Idle,
        })
    }

    /// Start an operation: the event is reset and set in a fresh OVERLAPPED.
    fn arm(&mut self) {
        use windows::Win32::System::Threading::ResetEvent;
        // SAFETY: no operation is pending on `overlapped` (the caller's
        // state says so), and the event is ours.
        unsafe {
            let _ = ResetEvent(self.event);
            *self.overlapped = std::mem::zeroed();
        }
        self.overlapped.hEvent = self.event;
    }

    /// The writer is gone: free the instance for the next one.
    fn disconnect(&mut self) {
        // SAFETY: our handle; nothing is pending.
        unsafe {
            let _ = windows::Win32::System::Pipes::DisconnectNamedPipe(self.handle);
        }
        self.state = PipeState::Idle;
    }

    /// Wait up to `timeout_ms` for bytes, and copy them into `out`: `Some(n)`
    /// with `n > 0`, or `None` when nothing came (no writer yet, a writer
    /// that left, a writer that is silent).
    pub fn read(&mut self, out: &mut [u8], timeout_ms: u32) -> Option<usize> {
        use windows::Win32::Foundation::GetLastError;
        use windows::Win32::Storage::FileSystem::ReadFile;
        use windows::Win32::System::IO::GetOverlappedResult;
        use windows::Win32::System::Pipes::ConnectNamedPipe;
        use windows::Win32::System::Threading::WaitForSingleObject;

        loop {
            match self.state {
                PipeState::Idle => {
                    self.arm();
                    // SAFETY: our handle and our boxed OVERLAPPED.
                    let connected =
                        unsafe { ConnectNamedPipe(self.handle, Some(&mut *self.overlapped)) };
                    let error = unsafe { GetLastError().0 };
                    self.state = match connected {
                        Ok(()) => PipeState::Connected,
                        Err(_) if error == Self::ERROR_PIPE_CONNECTED => PipeState::Connected,
                        Err(_) if error == Self::ERROR_IO_PENDING => PipeState::Connecting,
                        // A writer that came and went before the connect.
                        Err(_) if error == Self::ERROR_NO_DATA => {
                            self.disconnect();
                            return None;
                        }
                        Err(e) => {
                            log::debug!("ConnectNamedPipe: {e}");
                            std::thread::sleep(std::time::Duration::from_millis(u64::from(
                                timeout_ms,
                            )));
                            return None;
                        }
                    };
                }
                PipeState::Connecting | PipeState::Reading => {
                    // SAFETY: our event.
                    let wait = unsafe { WaitForSingleObject(self.event, timeout_ms) }.0;
                    if wait == Self::WAIT_TIMEOUT {
                        return None;
                    }
                    if wait != Self::WAIT_OBJECT_0 {
                        log::debug!("WaitForSingleObject returned {wait:#x}");
                        return None;
                    }
                    let mut transferred = 0u32;
                    // SAFETY: the operation on `overlapped` has completed.
                    let done = unsafe {
                        GetOverlappedResult(self.handle, &*self.overlapped, &mut transferred, false)
                    };
                    let was_reading = self.state == PipeState::Reading;
                    match done {
                        Ok(()) if was_reading && transferred > 0 => {
                            self.state = PipeState::Connected;
                            return Some(self.take(out, transferred as usize));
                        }
                        Ok(()) if was_reading => self.disconnect(),
                        Ok(()) => self.state = PipeState::Connected,
                        // The writer left (broken pipe), or the connect failed.
                        Err(_) => self.disconnect(),
                    }
                    if self.state == PipeState::Idle {
                        return None;
                    }
                }
                PipeState::Connected => {
                    self.arm();
                    let want = self.buffer.len().min(out.len());
                    // SAFETY: `buffer` and `overlapped` are boxed and outlive
                    // the operation (it is cancelled and waited for on drop).
                    let read = unsafe {
                        ReadFile(
                            self.handle,
                            Some(&mut self.buffer[..want]),
                            None,
                            Some(&mut *self.overlapped),
                        )
                    };
                    let error = unsafe { GetLastError().0 };
                    match read {
                        // Completed at once: the result is read as for one
                        // that was pending (the event is signaled).
                        Ok(()) => self.state = PipeState::Reading,
                        Err(_) if error == Self::ERROR_IO_PENDING => {
                            self.state = PipeState::Reading
                        }
                        Err(_) => {
                            self.disconnect();
                            return None;
                        }
                    }
                }
            }
        }
    }

    /// Hand over the `n` bytes the read left in the buffer.
    fn take(&mut self, out: &mut [u8], n: usize) -> usize {
        let n = n.min(out.len());
        out[..n].copy_from_slice(&self.buffer[..n]);
        n
    }
}

#[cfg(windows)]
impl Drop for NamedPipeSource {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult};
        // SAFETY: our handles; a pending operation is cancelled and waited
        // for before the OVERLAPPED and the buffer it writes to are freed.
        unsafe {
            if matches!(self.state, PipeState::Connecting | PipeState::Reading) {
                let _ = CancelIoEx(self.handle, Some(&*self.overlapped));
                let mut transferred = 0u32;
                let _ = GetOverlappedResult(self.handle, &*self.overlapped, &mut transferred, true);
            }
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.event);
        }
    }
}

#[cfg(all(test, windows))]
mod pipe_tests {
    use super::NamedPipeSource;
    use std::io::Write;

    fn name(tag: &str) -> String {
        format!(r"\\.\pipe\orender-test-{}-{tag}", std::process::id())
    }

    /// Read until `want` bytes came or `tries` timeouts passed.
    fn read_all(pipe: &mut NamedPipeSource, want: usize, tries: usize) -> Vec<u8> {
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        for _ in 0..tries {
            if let Some(n) = pipe.read(&mut buf, 50) {
                got.extend_from_slice(&buf[..n]);
            }
            if got.len() >= want {
                break;
            }
        }
        got
    }

    /// With no writer a read times out, again and again; what a writer
    /// sends comes out in order; and after it leaves, the next writer is
    /// served on the same pipe.
    #[test]
    fn writers_come_and_go_and_reads_time_out_between_them() {
        let name = name("come-and-go");
        let mut pipe = NamedPipeSource::create(&name, 4096).unwrap();
        let mut buf = [0u8; 16];
        let started = std::time::Instant::now();
        assert_eq!(pipe.read(&mut buf, 30), None);
        assert_eq!(pipe.read(&mut buf, 30), None);
        assert!(started.elapsed() >= std::time::Duration::from_millis(50));

        for round in 0..2u8 {
            let data: Vec<u8> = (0..10_000u32).map(|i| (i as u8) ^ round).collect();
            let (path, sent) = (name.clone(), data.clone());
            let writer = std::thread::spawn(move || {
                let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                file.write_all(&sent).unwrap();
            });
            let got = read_all(&mut pipe, data.len(), 200);
            writer.join().unwrap();
            assert_eq!(got, data, "round {round}");
            // The writer is gone: reads time out until the next one.
            assert_eq!(read_all(&mut pipe, 1, 3), Vec::<u8>::new());
        }
    }

    /// Dropping the source with a connect or a read pending does not hang.
    #[test]
    fn a_pending_operation_is_cancelled_on_drop() {
        let mut pipe = NamedPipeSource::create(&name("drop"), 4096).unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(pipe.read(&mut buf, 10), None);
        drop(pipe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path as the C calls take it: its bytes, which need not be UTF-8.
    #[cfg(unix)]
    fn c_path(path: &Path) -> std::ffi::CString {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap()
    }

    /// A FIFO for this user alone, as the engine makes its input.
    #[cfg(unix)]
    fn mkfifo(path: &Path) {
        let c = c_path(path);
        // SAFETY: valid NUL-terminated path.
        assert_eq!(
            unsafe { libc::mkfifo(c.as_ptr(), 0o600) },
            0,
            "{}",
            path.display()
        );
    }

    /// The pipe is never open to everyone, and only the service's lets the
    /// desktop's player in.
    #[test]
    fn the_windows_pipe_is_not_open_to_everyone() {
        for service in [false, true] {
            let sddl = pipe_sddl(service);
            assert!(sddl.starts_with("D:P"), "a protected DACL: {sddl}");
            assert!(!sddl.contains(";;;WD)"), "Everyone: {sddl}");
            assert!(!sddl.contains(";;;AU)"), "Authenticated Users: {sddl}");
            assert!(!sddl.contains(";;;NU)"), "network logons: {sddl}");
            assert!(
                sddl.contains("(A;;GA;;;OW)"),
                "the engine's own account: {sddl}"
            );
            assert_eq!(
                sddl.contains(";;;IU)"),
                service,
                "interactive users: {sddl}"
            );
        }
    }

    /// Interactive users hold the right to create an instance of the
    /// service's pipe (it comes with generic write): the instance count is
    /// what refuses them.
    #[test]
    fn nobody_adds_an_instance_to_the_services_pipe() {
        assert_eq!(pipe_max_instances(true), 1);
        assert!(pipe_max_instances(false) > 1);
    }

    /// The FIFO an earlier release made (0666) is narrowed when it is
    /// opened; one shared on purpose through a group is left as it is.
    #[cfg(unix)]
    #[test]
    fn an_old_open_fifo_is_made_private_and_a_group_one_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("legacy");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        // Read and write: opening a FIFO for one of them waits for the other.
        let open = |path: &Path| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap()
        };

        let old = dir.join("old.pipe");
        mkfifo(&old);
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(narrow_legacy_fifo(&open(&old), &old).unwrap());
        assert_eq!(mode(&old), 0o600);
        // Once narrowed, nothing more to do.
        assert!(!narrow_legacy_fifo(&open(&old), &old).unwrap());

        for shared in [0o620, 0o660] {
            let fifo = dir.join(format!("shared-{shared:o}.pipe"));
            mkfifo(&fifo);
            std::fs::set_permissions(&fifo, std::fs::Permissions::from_mode(shared)).unwrap();
            assert!(!narrow_legacy_fifo(&open(&fifo), &fifo).unwrap());
            assert_eq!(mode(&fifo), shared, "{shared:o}");
        }

        // Not a FIFO: not this function's, whatever its mode.
        let file = dir.join("film.bin");
        std::fs::write(&file, b"x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(!narrow_legacy_fifo(&std::fs::File::open(&file).unwrap(), &file).unwrap());
        assert_eq!(mode(&file), 0o666);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sys-input-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A FIFO of this user's is taken as it is.
    #[cfg(unix)]
    #[test]
    fn this_users_own_fifo_is_taken() {
        let dir = scratch("mode");
        let fifo = dir.join("in.pipe");
        mkfifo(&fifo);
        let meta = std::fs::metadata(&fifo).unwrap();
        check_input_fifo(&meta, &fifo).expect("this user's own FIFO");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A FIFO whose path is not UTF-8 (a temporary directory may be named
    /// so) is made and checked like any other. Not on macOS, whose file
    /// systems refuse such a name.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_fifo_path_need_not_be_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let dir = scratch("bytes");
        let fifo = dir.join(std::ffi::OsStr::from_bytes(b"in-\xff.pipe"));
        mkfifo(&fifo);
        let meta = std::fs::metadata(&fifo).unwrap();
        check_input_fifo(&meta, &fifo).expect("this user's own FIFO");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A FIFO another account made at the input path is refused. Making one
    /// for another account takes root: elsewhere the case is skipped.
    #[cfg(unix)]
    #[test]
    fn a_fifo_another_account_made_is_refused() {
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let dir = scratch("foreign");
        let fifo = dir.join("in.pipe");
        mkfifo(&fifo);
        let c = c_path(&fifo);
        assert_eq!(unsafe { libc::chown(c.as_ptr(), 65534, 65534) }, 0);
        let meta = std::fs::metadata(&fifo).unwrap();
        let err = check_input_fifo(&meta, &fifo).expect_err("a foreign FIFO was taken");
        assert!(format!("{err:#}").contains("another account"), "{err:#}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
