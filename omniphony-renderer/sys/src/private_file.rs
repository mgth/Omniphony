//! Files only the engine's own account reads: its remote-control identity
//! (a private key) and its paired-client registry.
//!
//! On Unix, mode 0600. On Windows the config directory they sit in is
//! shared on purpose (every account edits `config.yaml`, and the installer
//! and Studio grant the Users group Modify on it, recursively), so the files
//! carry their own protected DACL — SYSTEM, the administrators and the
//! file's owner, nobody else — set when the file is created, before any byte
//! is written. An existing one is read only through [`open_private`]: one
//! handle, opened without following a link, on which its type and owner are
//! checked and its private access set again, failing closed, before a byte
//! of it is read.

use std::fs::File;
use std::io;
use std::path::Path;

/// The DACL of a private file, in SDDL: protected (nothing inherited from
/// the folder), full access for SYSTEM, the administrators and the owner.
#[cfg(any(windows, test))]
pub const PRIVATE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)";

/// Create `path`, which must not exist (never opened through a file or a
/// link already there), readable and writable by its owner only.
pub fn create_new(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        windows_impl::create_new(path)
    }
    #[cfg(not(windows))]
    {
        let mut options = File::options();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }
}

/// Open the existing credential file at `path` for reading, only if it is
/// the engine's own: a regular file (never through a link: a symbolic link
/// or a junction at that name is refused), owned by the engine's account,
/// SYSTEM or the administrators (on Unix its own user or root), whose
/// private access (the protected DACL, mode 0600) is set again on the same
/// handle. Any of these that cannot be established is an error, and nothing
/// is read: the checks, the repair and the read all go through the handle
/// returned, so the file read is the file checked. `NotFound` when there is
/// none.
pub fn open_private(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        windows_impl::open_private(path)
    }
    #[cfg(not(windows))]
    {
        let mut options = File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
            let file = options.open(path).map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    untrusted(path, "a link")
                } else {
                    e
                }
            })?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(untrusted(path, "not a regular file"));
            }
            // A second name for it is someone else's file under ours: a
            // hard link to a file of root's would pass the owner check and
            // have its mode changed below.
            if meta.nlink() != 1 {
                return Err(untrusted(path, "a file with another name (a hard link)"));
            }
            if meta.uid() != 0 && meta.uid() != unsafe { libc::geteuid() } {
                return Err(owned_by_another(path));
            }
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            options.open(path)
        }
    }
}

/// What marks an [`open_private`] refusal as "owned by another account".
#[derive(Debug)]
struct OwnedByAnother(String);

impl std::fmt::Display for OwnedByAnother {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OwnedByAnother {}

/// The error for a credential file that belongs to another account.
fn owned_by_another(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        OwnedByAnother(format!(
            "{}: owned by another account, so not this engine's own",
            path.display()
        )),
    )
}

/// Whether `error`, from [`open_private`] or [`create_new`], says the file is
/// another account's: the system refused this account the file, or the file
/// is there and owned by someone else. A link, a second name or a file that
/// is not a regular one are refused too, and are not this.
pub fn is_another_accounts(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
        && (error.raw_os_error().is_some()
            || error
                .get_ref()
                .is_some_and(|inner| inner.is::<OwnedByAnother>()))
}

/// The error for a credential file that is not the engine's own.
fn untrusted(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{}: {why}, so not this engine's own", path.display()),
    )
}

#[cfg(windows)]
mod windows_impl {
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;

    use windows::Win32::Foundation::{
        BOOL, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
    };
    use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows::Win32::Security::{
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        SECURITY_ATTRIBUTES,
    };
    use windows::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_MODE,
    };
    use windows::core::PCWSTR;

    fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        text.as_ref()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// The system's descriptor for [`super::PRIVATE_SDDL`], freed with it.
    struct Descriptor(PSECURITY_DESCRIPTOR);

    impl Descriptor {
        fn private() -> io::Result<Self> {
            let sddl = wide(super::PRIVATE_SDDL);
            let mut psd = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl.as_ptr()),
                    1, // SDDL_REVISION_1
                    &mut psd,
                    None,
                )
            }
            .map_err(io::Error::other)?;
            Ok(Self(psd))
        }
    }

    impl Drop for Descriptor {
        fn drop(&mut self) {
            unsafe {
                let _ = LocalFree(HLOCAL(self.0.0));
            }
        }
    }

    pub(super) fn create_new(path: &Path) -> io::Result<File> {
        let descriptor = Descriptor::private()?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: BOOL(0),
        };
        let name = wide(path.as_os_str());
        let handle = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_MODE(0),
                Some(&sa as *const SECURITY_ATTRIBUTES),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                HANDLE::default(),
            )
        }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
        Ok(unsafe { File::from_raw_handle(handle.0 as _) })
    }

    /// The file's DACL as SDDL, read back from the system.
    #[cfg(test)]
    pub(super) fn dacl_sddl(path: &Path) -> io::Result<String> {
        use windows::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SE_FILE_OBJECT,
        };
        let name = wide(path.as_os_str());
        let mut psd = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(name.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                &mut psd,
            )
        };
        if status.0 != 0 {
            return Err(io::Error::from_raw_os_error(status.0 as i32));
        }
        let descriptor = Descriptor(psd);
        let mut text = windows::core::PWSTR::null();
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor.0,
                1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                None,
            )
        }
        .map_err(io::Error::other)?;
        let sddl = unsafe { text.to_string() }.map_err(io::Error::other);
        unsafe {
            let _ = LocalFree(HLOCAL(text.0 as _));
        }
        sddl
    }

    /// A SID as its string form (`S-1-5-18`), the system's buffer freed.
    fn sid_string(sid: windows::Win32::Foundation::PSID) -> io::Result<String> {
        use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
        let mut text = windows::core::PWSTR::null();
        unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(io::Error::other)?;
        let string = unsafe { text.to_string() }.map_err(io::Error::other);
        unsafe {
            let _ = LocalFree(HLOCAL(text.0 as _));
        }
        string
    }

    /// This process's account, as a SID string.
    fn own_sid() -> io::Result<String> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(io::Error::other)?;
        let mut buffer = vec![0u64; 64];
        let mut length = 0u32;
        let read = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                (buffer.len() * 8) as u32,
                &mut length,
            )
        };
        unsafe {
            let _ = CloseHandle(token);
        }
        read.map_err(io::Error::other)?;
        let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
        sid_string(user.User.Sid)
    }

    pub(super) fn open_private(path: &Path) -> io::Result<File> {
        use std::os::windows::fs::MetadataExt;
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::PSID;
        use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
        use windows::Win32::Security::{OWNER_SECURITY_INFORMATION, SetKernelObjectSecurity};
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, OPEN_EXISTING,
        };
        const READ_CONTROL: u32 = 0x0002_0000;
        const WRITE_DAC: u32 = 0x0004_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

        // Not through a link, and nobody else writes or deletes it while
        // it is open (shared for reading only).
        let name = wide(path.as_os_str());
        let handle = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                GENERIC_READ.0 | READ_CONTROL | WRITE_DAC,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                HANDLE::default(),
            )
        }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
        let file = unsafe { File::from_raw_handle(handle.0 as _) };
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(super::untrusted(path, "a link"));
        }
        if !meta.is_file() {
            return Err(super::untrusted(path, "not a regular file"));
        }
        let handle = HANDLE(file.as_raw_handle() as _);
        // A second name for it is someone else's file under ours: a hard
        // link to a file of SYSTEM's would pass the owner check and have
        // its DACL replaced below.
        let mut info = windows::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            windows::Win32::Storage::FileSystem::GetFileInformationByHandle(handle, &mut info)
        }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
        if info.nNumberOfLinks != 1 {
            return Err(super::untrusted(
                path,
                "a file with another name (a hard link)",
            ));
        }

        let mut owner = PSID::default();
        let mut psd = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                None,
                None,
                Some(&mut psd),
            )
        };
        if status.0 != 0 {
            return Err(io::Error::from_raw_os_error(status.0 as i32));
        }
        // `owner` points into the descriptor: read before it is freed.
        let descriptor = Descriptor(psd);
        let owner = sid_string(owner)?;
        drop(descriptor);
        // SYSTEM, the administrators, or this process's own account.
        if owner != "S-1-5-18" && owner != "S-1-5-32-544" && owner != own_sid()? {
            return Err(super::owned_by_another(path));
        }

        // The whole descriptor, its "protected" control bit included: the
        // DACL replaces every entry the file had, inherited or added.
        let private = Descriptor::private()?;
        unsafe {
            SetKernelObjectSecurity(
                handle,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                private.0,
            )
        }
        .map_err(io::Error::other)?;
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_private_dacl_is_protected_and_names_no_group_of_users() {
        assert!(PRIVATE_SDDL.starts_with("D:P"));
        for broad in [";BU)", ";AU)", ";WD)", ";IU)", ";US)"] {
            assert!(!PRIVATE_SDDL.contains(broad), "{broad}");
        }
    }

    #[test]
    fn a_private_file_is_created_anew_and_its_owners_only() {
        use std::io::Read;
        let dir = std::env::temp_dir().join(format!("private-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret");
        {
            use std::io::Write;
            let mut file = create_new(&path).unwrap();
            file.write_all(b"key").unwrap();
        }
        assert!(
            create_new(&path).is_err(),
            "never opened through what is there"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
            drop(open_private(&path).unwrap());
            assert_eq!(mode(&path), 0o600, "its access set again on open");
            // A link at the name is never followed, a folder never read.
            let link = dir.join("link");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert_eq!(
                open_private(&link).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            std::fs::create_dir(dir.join("folder")).unwrap();
            assert!(open_private(&dir.join("folder")).is_err());
        }
        #[cfg(windows)]
        {
            let sddl = windows_impl::dacl_sddl(&path).unwrap();
            assert!(sddl.starts_with("D:P"), "protected: {sddl}");
            for broad in [";BU)", ";AU)", ";WD)"] {
                assert!(!sddl.contains(broad), "{sddl}");
            }
            drop(open_private(&path).unwrap());
            let again = windows_impl::dacl_sddl(&path).unwrap();
            assert!(again.starts_with("D:P"), "after open: {again}");
        }
        assert_eq!(
            open_private(&dir.join("absent")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        // A second name for a file is refused under either name.
        let other = dir.join("other");
        std::fs::write(&other, b"x").unwrap();
        std::fs::hard_link(&other, dir.join("hard")).unwrap();
        for name in ["other", "hard"] {
            assert_eq!(
                open_private(&dir.join(name)).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{name}"
            );
        }
        let mut text = Vec::new();
        open_private(&path).unwrap().read_to_end(&mut text).unwrap();
        assert_eq!(text, b"key", "its creator owns it, and reads it");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
