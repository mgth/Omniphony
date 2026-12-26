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

/// An account [`hand_over`] gives a credential file to, or takes it from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Account<'a> {
    /// The virtual account of the Windows service of that name
    /// (`NT SERVICE\<name>`), which the service runs as.
    Service(&'a str),
    /// The account this process runs as.
    Me,
}

/// Give the credential file at `path` to `to`, Windows only: its owner set
/// to that account and its private access (the protected DACL, which grants
/// the owner) set again, on one handle opened without following a link,
/// after the same checks as [`open_private`] (a regular file, never a link,
/// never a file with a second name), while its folder is held open where it
/// is (not a link, not reached through one). The account that had it loses
/// it. Only a file of SYSTEM's, the administrators', this account's, `to`'s
/// already or `also_from`'s is handed over, and only one whose access is
/// private already, as [`create_new`] makes it: another account's, or one
/// another account may open, is refused and left as it is. `Ok(false)` when
/// there is none. Naming another
/// account as the owner takes an administrator, whose restore privilege
/// this enables.
///
/// What the installer and Studio do when they install the renderer service
/// (the files go to the service, which alone keeps remote control on that
/// machine) and when they remove it (back to the account that removes it).
pub fn hand_over(path: &Path, to: Account<'_>, also_from: Option<Account<'_>>) -> io::Result<bool> {
    #[cfg(windows)]
    {
        windows_impl::hand_over(path, to, also_from)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, to, also_from);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "credential files are handed over on Windows only",
        ))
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

    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows::Win32::Security::{
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        SECURITY_ATTRIBUTES,
    };
    use windows::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_MODE,
    };
    use windows::core::BOOL;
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
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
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
                None,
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
            let _ = LocalFree(Some(HLOCAL(text.0 as _)));
        }
        sddl
    }

    /// Give the file the DACL `sddl` says (tests).
    #[cfg(test)]
    pub(super) fn set_dacl(path: &Path, sddl: &str) -> io::Result<()> {
        use windows::Win32::Security::SetFileSecurityW;
        let sddl = wide(sddl);
        let mut psd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                1,
                &mut psd,
                None,
            )
        }
        .map_err(io::Error::other)?;
        let descriptor = Descriptor(psd);
        let name = wide(path.as_os_str());
        unsafe {
            SetFileSecurityW(
                PCWSTR(name.as_ptr()),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor.0,
            )
        }
        .ok()
        .map_err(io::Error::other)
    }

    /// A SID as its string form (`S-1-5-18`), the system's buffer freed.
    fn sid_string(sid: windows::Win32::Security::PSID) -> io::Result<String> {
        use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
        let mut text = windows::core::PWSTR::null();
        unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(io::Error::other)?;
        let string = unsafe { text.to_string() }.map_err(io::Error::other);
        unsafe {
            let _ = LocalFree(Some(HLOCAL(text.0 as _)));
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

    /// The handle of `file` (opened at `path` without following a link),
    /// once it is known to be a regular file, not a link, with no other
    /// name: a hard link to a file of SYSTEM's would pass an owner check and
    /// have its access replaced.
    fn regular_and_alone(file: &File, path: &Path) -> io::Result<HANDLE> {
        use std::os::windows::fs::MetadataExt;
        use std::os::windows::io::AsRawHandle;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(super::untrusted(path, "a link"));
        }
        if !meta.is_file() {
            return Err(super::untrusted(path, "not a regular file"));
        }
        let handle = HANDLE(file.as_raw_handle() as _);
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
        Ok(handle)
    }

    /// The SID of `NT SERVICE\<service>` as a string: the virtual account
    /// the service runs as. An error when the system knows no such account
    /// (the service is not installed).
    fn service_sid(service: &str) -> io::Result<String> {
        use windows::Win32::Security::PSID;
        use windows::Win32::Security::{LookupAccountNameW, SID_NAME_USE};
        let account = wide(format!("NT SERVICE\\{service}"));
        let mut sid = vec![0u64; 16];
        let mut sid_len = (sid.len() * 8) as u32;
        let mut domain = vec![0u16; 256];
        let mut domain_len = domain.len() as u32;
        let mut kind = SID_NAME_USE::default();
        unsafe {
            LookupAccountNameW(
                PCWSTR::null(),
                PCWSTR(account.as_ptr()),
                Some(PSID(sid.as_mut_ptr().cast())),
                &mut sid_len,
                Some(windows::core::PWSTR(domain.as_mut_ptr())),
                &mut domain_len,
                &mut kind,
            )
        }
        .map_err(|e| io::Error::other(format!("no account NT SERVICE\\{service} ({e})")))?;
        sid_string(PSID(sid.as_mut_ptr().cast()))
    }

    /// Enable `privilege` (`SeRestorePrivilege`) in this process's token:
    /// an error when the account does not hold it.
    fn enable_privilege(privilege: &str) -> io::Result<()> {
        use windows::Win32::Foundation::{CloseHandle, GetLastError, LUID, WIN32_ERROR};
        use windows::Win32::Security::{
            AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
            SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        const ERROR_NOT_ALL_ASSIGNED: WIN32_ERROR = WIN32_ERROR(1300);
        let name = wide(privilege);
        let mut luid = LUID::default();
        unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(name.as_ptr()), &mut luid) }
            .map_err(io::Error::other)?;
        let mut token = HANDLE::default();
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
        }
        .map_err(io::Error::other)?;
        let wanted = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let adjusted = unsafe { AdjustTokenPrivileges(token, false, Some(&wanted), 0, None, None) };
        // Succeeds without the privilege, and says so only here.
        let missing = unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED;
        unsafe {
            let _ = CloseHandle(token);
        }
        adjusted.map_err(io::Error::other)?;
        if missing {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("this account does not hold {privilege}: run it as an administrator"),
            ));
        }
        Ok(())
    }

    fn account_sid(account: super::Account<'_>) -> io::Result<String> {
        match account {
            super::Account::Service(service) => service_sid(service),
            super::Account::Me => own_sid(),
        }
    }

    pub(super) fn hand_over(
        path: &Path,
        to: super::Account<'_>,
        also_from: Option<super::Account<'_>>,
    ) -> io::Result<bool> {
        use windows::Win32::Security::{OWNER_SECURITY_INFORMATION, SetKernelObjectSecurity};
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            OPEN_EXISTING,
        };
        const FILE_READ_DATA: u32 = 0x0001;
        const READ_CONTROL: u32 = 0x0002_0000;
        const WRITE_DAC: u32 = 0x0004_0000;
        const WRITE_OWNER: u32 = 0x0008_0000;

        if let super::Account::Service(_) = to {
            enable_privilege("SeRestorePrivilege")?;
        }
        let owner = account_sid(to)?;
        // Whose file may be handed over: SYSTEM's, the administrators',
        // this account's, the new owner's already, and `also_from`'s.
        // Another account's is refused: a key or a client list a user left
        // there would otherwise become the service's.
        let mut owners = vec![
            SYSTEM.to_string(),
            ADMINISTRATORS.to_string(),
            own_sid()?,
            owner.clone(),
        ];
        match also_from {
            // Even once the service is gone: its files are still its SID's.
            Some(super::Account::Service(service)) => owners.push(service_sid_of_name(service)?),
            Some(super::Account::Me) => owners.push(own_sid()?),
            None => {}
        }
        // The folder stays where it is while the file is opened in it.
        let folder = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let _folder = match hold_folder(folder) {
            Ok(folder) => folder,
            // No folder, so no file to hand over.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        // Not through a link; nobody else writes or deletes it while it is
        // open (it is opened for reading, so its sharing is enforced).
        // Backup semantics: an administrator opens the file of another
        // account through the restore privilege.
        let name = wide(path.as_os_str());
        let handle = match unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                FILE_READ_DATA | READ_CONTROL | WRITE_DAC | WRITE_OWNER,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        } {
            Ok(handle) => handle,
            Err(e) => {
                let e = io::Error::from_raw_os_error(e.code().0 & 0xffff);
                return if e.kind() == io::ErrorKind::NotFound {
                    Ok(false)
                } else {
                    Err(e)
                };
            }
        };
        let file = unsafe { File::from_raw_handle(handle.0 as _) };
        let handle = regular_and_alone(&file, path)?;
        let current = owner_of(handle)?;
        if !owners.contains(&current) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{}: owned by another account ({current}), not handed over: remove it, \
                     then pair the clients again",
                    path.display()
                ),
            ));
        }
        // The owner alone does not say who wrote it: the folder lets every
        // user rename and rewrite the files that inherit its access.
        if !is_private(handle, &current)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{}: open to other accounts, so perhaps not written by its owner, not \
                     handed over: remove it, then pair the clients again",
                    path.display()
                ),
            ));
        }
        // The owner and the private DACL together, on the handle checked.
        let sddl = wide(format!("O:{owner}{}", super::PRIVATE_SDDL));
        let mut psd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                1,
                &mut psd,
                None,
            )
        }
        .map_err(io::Error::other)?;
        let descriptor = Descriptor(psd);
        unsafe {
            SetKernelObjectSecurity(
                handle,
                OWNER_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor.0,
            )
        }
        .map_err(io::Error::other)?;
        drop(file);
        Ok(true)
    }

    /// The file's owner, as a SID string.
    #[cfg(test)]
    pub(super) fn owner_sid(path: &Path) -> io::Result<String> {
        use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
        use windows::Win32::Security::OWNER_SECURITY_INFORMATION;
        use windows::Win32::Security::PSID;
        let name = wide(path.as_os_str());
        let mut owner = PSID::default();
        let mut psd = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(name.as_ptr()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner),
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
        let sid = sid_string(owner);
        drop(descriptor);
        sid
    }

    /// This process's account, as a SID string (tests).
    #[cfg(test)]
    pub(super) fn me() -> io::Result<String> {
        own_sid()
    }

    const SYSTEM: &str = "S-1-5-18";
    const ADMINISTRATORS: &str = "S-1-5-32-544";

    /// The owner of the object open on `handle`, as a SID string.
    fn owner_of(handle: HANDLE) -> io::Result<String> {
        use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
        use windows::Win32::Security::OWNER_SECURITY_INFORMATION;
        use windows::Win32::Security::PSID;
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
        let owner = sid_string(owner);
        drop(descriptor);
        owner
    }

    /// Whether only SYSTEM, the administrators and `owner`, the file's
    /// owner, have access to the object open on `handle`: its DACL is
    /// protected (nothing inherited from the folder) and grants nobody else
    /// anything. A file without a DACL, which is everyone's, is not private,
    /// nor is one with an entry of a kind not read here.
    fn is_private(handle: HANDLE, owner: &str) -> io::Result<bool> {
        use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
        use windows::Win32::Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, GetAce, GetSecurityDescriptorControl, PSID,
            SE_DACL_PROTECTED,
        };
        const OWNER_RIGHTS: &str = "S-1-3-4";
        const ACCESS_ALLOWED: u8 = 0;
        const ACCESS_DENIED: u8 = 1;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut psd = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut dacl),
                None,
                Some(&mut psd),
            )
        };
        if status.0 != 0 {
            return Err(io::Error::from_raw_os_error(status.0 as i32));
        }
        // `dacl` points into the descriptor, freed when this returns.
        let descriptor = Descriptor(psd);
        let mut control = 0u16;
        let mut revision = 0u32;
        unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) }
            .map_err(io::Error::other)?;
        if dacl.is_null() || control & SE_DACL_PROTECTED.0 == 0 {
            return Ok(false);
        }
        for index in 0..u32::from(unsafe { (*dacl).AceCount }) {
            let mut ace = std::ptr::null_mut();
            unsafe { GetAce(dacl, index, &mut ace) }.map_err(io::Error::other)?;
            match unsafe { (*ace.cast::<ACE_HEADER>()).AceType } {
                ACCESS_DENIED => {}
                ACCESS_ALLOWED => {
                    let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
                    let sid = PSID(unsafe { std::ptr::addr_of_mut!((*allowed).SidStart) }.cast());
                    let sid = sid_string(sid)?;
                    if ![SYSTEM, ADMINISTRATORS, OWNER_RIGHTS, owner].contains(&sid.as_str()) {
                        return Ok(false);
                    }
                }
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// The folder `dir`, held open until the returned file is dropped, so
    /// nobody renames it, or puts a link in its place, meanwhile: opened
    /// without following a link, shared for reading and writing but not
    /// for deleting (a rename is a delete), and refused when it is a link
    /// or is reached through one (its path, as the system resolves it, is
    /// not the one asked for).
    fn hold_folder(dir: &Path) -> io::Result<File> {
        use std::os::windows::fs::MetadataExt;
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED,
            FILE_SHARE_READ, FILE_SHARE_WRITE, GetFinalPathNameByHandleW, OPEN_EXISTING,
        };
        const FILE_LIST_DIRECTORY: u32 = 0x0001;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        let asked = std::path::absolute(dir)?;
        let name = wide(asked.as_os_str());
        let handle = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
        let folder = unsafe { File::from_raw_handle(handle.0 as _) };
        let meta = folder.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !meta.is_dir() {
            return Err(super::untrusted(dir, "a link, or not a folder"));
        }
        let mut buf = vec![0u16; 32 * 1024];
        let len = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(folder.as_raw_handle() as _),
                &mut buf,
                FILE_NAME_NORMALIZED,
            )
        } as usize;
        if len == 0 || len > buf.len() {
            return Err(io::Error::last_os_error());
        }
        // `\\?\C:\…` and `\\?\UNC\server\…` made plain, then in their
        // long form: `RUNNER~1` and the like are not links (Windows resolves
        // to long names, Wine keeps the ones opened).
        let normal = |p: &str| -> String {
            let plain = if let Some(rest) = p.strip_prefix(r"\\?\UNC\") {
                format!(r"\\{rest}")
            } else {
                p.strip_prefix(r"\\?\").unwrap_or(p).to_string()
            };
            long_path(Path::new(&plain))
                .trim_end_matches('\\')
                .to_string()
        };
        let resolved = normal(&String::from_utf16_lossy(&buf[..len]));
        let asked = normal(&asked.to_string_lossy());
        let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        if !same(&resolved, &asked) {
            return Err(super::untrusted(dir, "reached through a link"));
        }
        Ok(folder)
    }

    /// `path` with its short (8.3) names expanded; as it is when that fails.
    fn long_path(path: &Path) -> String {
        use windows::Win32::Storage::FileSystem::GetLongPathNameW;
        let name = wide(path.as_os_str());
        let mut buf = vec![0u16; 32 * 1024];
        let len = unsafe { GetLongPathNameW(PCWSTR(name.as_ptr()), Some(&mut buf)) } as usize;
        if len == 0 || len > buf.len() {
            return path.to_string_lossy().into_owned();
        }
        String::from_utf16_lossy(&buf[..len])
    }

    /// `path` in its short (8.3) form, when it has one that differs.
    #[cfg(test)]
    pub(super) fn short_path(path: &Path) -> Option<std::path::PathBuf> {
        use windows::Win32::Storage::FileSystem::GetShortPathNameW;
        let name = wide(path.as_os_str());
        let mut buf = vec![0u16; 32 * 1024];
        let len = unsafe { GetShortPathNameW(PCWSTR(name.as_ptr()), Some(&mut buf)) } as usize;
        if len == 0 || len > buf.len() {
            return None;
        }
        let short = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len]));
        (short != path).then_some(short)
    }

    /// The SID of the service `service`'s account, made from its name as
    /// the system makes it, whether or not the service still exists: the
    /// files of a service that was removed are still its SID's.
    pub(super) fn service_sid_of_name(service: &str) -> io::Result<String> {
        use windows::Wdk::Storage::FileSystem::RtlCreateServiceSid;
        use windows::Win32::Foundation::UNICODE_STRING;
        use windows::Win32::Security::PSID;
        let mut name: Vec<u16> = service.encode_utf16().collect();
        let bytes = u16::try_from(name.len() * 2)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "service name too long"))?;
        let unicode = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: windows::core::PWSTR(name.as_mut_ptr()),
        };
        let mut sid = vec![0u64; 16];
        let mut sid_len = (sid.len() * 8) as u32;
        let status = unsafe {
            RtlCreateServiceSid(&unicode, Some(PSID(sid.as_mut_ptr().cast())), &mut sid_len)
        };
        if status.0 < 0 {
            return Err(io::Error::other(format!(
                "no service SID for {service} (NTSTATUS {:#x})",
                status.0
            )));
        }
        sid_string(PSID(sid.as_mut_ptr().cast()))
    }

    pub(super) fn open_private(path: &Path) -> io::Result<File> {
        use windows::Win32::Security::SetKernelObjectSecurity;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, OPEN_EXISTING,
        };
        const READ_CONTROL: u32 = 0x0002_0000;
        const WRITE_DAC: u32 = 0x0004_0000;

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
                None,
            )
        }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
        let file = unsafe { File::from_raw_handle(handle.0 as _) };
        let handle = regular_and_alone(&file, path)?;

        let owner = owner_of(handle)?;
        // SYSTEM, the administrators, or this process's own account.
        if owner != SYSTEM && owner != ADMINISTRATORS && owner != own_sid()? {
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

    /// Handing a file over takes the same checks as reading it: never a
    /// link, a second name or a folder; and only a file that is there.
    #[test]
    fn a_credential_file_is_handed_over_only_when_it_is_one() {
        let dir = std::env::temp_dir().join(format!("private-hand-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret");
        drop(create_new(&path).unwrap());
        #[cfg(not(windows))]
        assert_eq!(
            hand_over(&path, Account::Me, None).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        #[cfg(windows)]
        {
            assert!(!hand_over(&dir.join("absent"), Account::Me, None).unwrap());
            assert!(
                !hand_over(&dir.join("no-folder").join("x"), Account::Me, None).unwrap(),
                "no folder, nothing to hand over"
            );
            // A service's SID is made from its name, existing or not.
            assert_eq!(
                windows_impl::service_sid_of_name("TrustedInstaller").unwrap(),
                "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
            );
            // A path given with short (8.3) names is not a link.
            std::fs::create_dir_all(dir.join("long-folder-name")).unwrap();
            drop(create_new(&dir.join("long-folder-name").join("secret")).unwrap());
            let short = windows_impl::short_path(&dir.join("long-folder-name"));
            eprintln!("short form: {short:?}");
            if let Some(short) = short {
                assert!(hand_over(&short.join("secret"), Account::Me, None).unwrap());
            }
            assert!(hand_over(&path, Account::Me, None).unwrap());
            assert_eq!(
                windows_impl::owner_sid(&path).unwrap(),
                windows_impl::me().unwrap()
            );
            let sddl = windows_impl::dacl_sddl(&path).unwrap();
            assert!(sddl.starts_with("D:P"), "protected: {sddl}");
            drop(open_private(&path).unwrap());
            // A second name, and a folder, are refused.
            let other = dir.join("other");
            std::fs::write(&other, b"x").unwrap();
            std::fs::hard_link(&other, dir.join("hard")).unwrap();
            for name in ["other", "hard"] {
                assert_eq!(
                    hand_over(&dir.join(name), Account::Me, None)
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::PermissionDenied,
                    "{name}"
                );
            }
            // One with the folder's access, whoever owns it, is refused and
            // left as it is: others may have written it.
            let open = dir.join("open");
            std::fs::write(&open, b"x").unwrap();
            let before = windows_impl::dacl_sddl(&open).unwrap();
            assert_eq!(
                hand_over(&open, Account::Me, None).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{before}"
            );
            assert_eq!(windows_impl::dacl_sddl(&open).unwrap(), before);
            // So is a protected one that lets every user in, to change it
            // or only to read it.
            for users in ["(A;;0x1301bf;;;BU)", "(A;;FR;;;BU)"] {
                windows_impl::set_dacl(&open, &format!("{PRIVATE_SDDL}{users}")).unwrap();
                assert!(hand_over(&open, Account::Me, None).is_err(), "{users}");
            }
            windows_impl::set_dacl(&open, PRIVATE_SDDL).unwrap();
            assert!(hand_over(&open, Account::Me, None).unwrap());
            std::fs::create_dir(dir.join("folder")).unwrap();
            assert!(hand_over(&dir.join("folder"), Account::Me, None).is_err());
            // A folder that is a link is refused, and so is one reached
            // through a link.
            let real = dir.join("real");
            std::fs::create_dir_all(real.join("sub")).unwrap();
            drop(create_new(&real.join("secret")).unwrap());
            drop(create_new(&real.join("sub").join("secret")).unwrap());
            let linked = dir.join("linked");
            let linked_made = std::os::windows::fs::symlink_dir(&real, &linked).is_ok();
            eprintln!("folder link made: {linked_made}");
            if linked_made {
                assert!(hand_over(&linked.join("secret"), Account::Me, None).is_err());
                assert!(
                    hand_over(&linked.join("sub").join("secret"), Account::Me, None).is_err(),
                    "a link further up the path"
                );
                assert!(hand_over(&real.join("sub").join("secret"), Account::Me, None).unwrap());
            }
            // To a service's account, with an administrator's rights (as
            // the CI runs): TrustedInstaller is one on every Windows.
            match hand_over(&path, Account::Service("TrustedInstaller"), None) {
                Ok(true) => {
                    let owner = windows_impl::owner_sid(&path).unwrap();
                    assert!(owner.starts_with("S-1-5-80-"), "{owner}");
                    assert_ne!(owner, windows_impl::me().unwrap());
                    // Not this engine's own any more, until handed back.
                    assert!(is_another_accounts(&open_private(&path).unwrap_err()));
                    // Only from an account named as one it may come from.
                    assert_eq!(
                        hand_over(&path, Account::Me, None).unwrap_err().kind(),
                        io::ErrorKind::PermissionDenied,
                        "another account's file is refused"
                    );
                    assert!(
                        hand_over(
                            &path,
                            Account::Me,
                            Some(Account::Service("TrustedInstaller"))
                        )
                        .unwrap()
                    );
                    drop(open_private(&path).unwrap());
                }
                Ok(false) => panic!("the file is there"),
                Err(e) => eprintln!("no handover to a service account here ({e}): skipped"),
            }
            assert!(
                hand_over(&path, Account::Service("no-such-service-omniphony"), None).is_err(),
                "an account the system does not know"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
