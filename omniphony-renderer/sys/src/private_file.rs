//! Files only the engine's own account reads: its remote-control identity
//! (a private key) and its paired-client registry.
//!
//! On Unix, mode 0600. On Windows the config directory they sit in is
//! shared on purpose (every account edits `config.yaml`, and the installer
//! and Studio grant the Users group Modify on it, recursively), so the files
//! carry their own protected DACL — SYSTEM, the administrators and the
//! file's owner, nobody else — set when the file is created, before any byte
//! is written, and set again over whatever a recursive grant added since
//! each time the engine reads them ([`protect`]).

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

/// Give the existing file at `path` its private access again: on Windows
/// its protected DACL, replacing whatever was added to it; on Unix mode
/// 0600.
pub fn protect(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows_impl::protect(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        Ok(())
    }
}

/// Whether the existing file at `path` belongs to an account the engine
/// can trust with it: its own, SYSTEM or the administrators (on Unix, its
/// own user or root). A file another account left at that name — the
/// Windows config directory lets every user create files — is not to be
/// read as the engine's own credential: its owner could read and rewrite it
/// whatever DACL [`protect`] sets.
pub fn owner_is_trusted(path: &Path) -> io::Result<bool> {
    #[cfg(windows)]
    {
        windows_impl::owner_is_trusted(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::symlink_metadata(path)?.uid();
        Ok(owner == 0 || owner == unsafe { libc::geteuid() })
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        Ok(true)
    }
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

    pub(super) fn owner_is_trusted(path: &Path) -> io::Result<bool> {
        use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
        use windows::Win32::Security::OWNER_SECURITY_INFORMATION;
        let name = wide(path.as_os_str());
        let mut owner = windows::Win32::Foundation::PSID::default();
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
        // `owner` points into the descriptor: read before it is freed.
        let descriptor = Descriptor(psd);
        let owner = sid_string(owner)?;
        drop(descriptor);
        // SYSTEM, the administrators, or this process's own account.
        Ok(owner == "S-1-5-18" || owner == "S-1-5-32-544" || owner == own_sid()?)
    }

    pub(super) fn protect(path: &Path) -> io::Result<()> {
        use windows::Win32::Security::SetFileSecurityW;
        // The whole descriptor, its "protected" control bit included: the
        // DACL replaces every entry the file had, inherited or added.
        let descriptor = Descriptor::private()?;
        let name = wide(path.as_os_str());
        let done = unsafe {
            SetFileSecurityW(
                PCWSTR(name.as_ptr()),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor.0,
            )
        };
        if done.as_bool() {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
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
            protect(&path).unwrap();
            assert_eq!(mode(&path), 0o600);
        }
        #[cfg(windows)]
        {
            let sddl = windows_impl::dacl_sddl(&path).unwrap();
            assert!(sddl.starts_with("D:P"), "protected: {sddl}");
            for broad in [";BU)", ";AU)", ";WD)"] {
                assert!(!sddl.contains(broad), "{sddl}");
            }
            protect(&path).unwrap();
            let again = windows_impl::dacl_sddl(&path).unwrap();
            assert!(again.starts_with("D:P"), "after protect: {again}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"key");
        assert!(owner_is_trusted(&path).unwrap(), "its creator owns it");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
