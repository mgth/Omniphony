//! Whether a service may trust the tracker helper installed next to it.
//!
//! A Windows service ([`super::resolve::restrict_to_install_dir`]) starts the
//! helper with its own privileges, so the helper must be a file that only
//! the machine's administrators can change. Where it is installed proves
//! nothing (a custom folder under Program Files may let ordinary users add
//! files), so the permissions themselves are read: the helper file, the
//! folder it is in, and every folder above it up to the volume root, each by
//! its canonical path (links and junctions resolved first, so the folders
//! checked are the ones the file really lives in, and the path launched is
//! the one checked).
//!
//! The policy ([`check_descriptor`]) is pure and platform-independent:
//!
//! - The owner must be trusted (SYSTEM, Administrators, TrustedInstaller):
//!   an owner can always rewrite the access list.
//! - A NULL access list grants everyone everything: refused.
//! - Every access-allowed entry that applies to the object itself (inherit-
//!   only entries do not) and names any other account must grant none of
//!   the rights that matter for that object (generic rights are first mapped
//!   to the file rights they stand for):
//!   - the helper file: writing or appending its data, deleting (replacing)
//!     it, changing its permissions or owner;
//!   - the helper's folder: adding a file (a DLL planted beside the helper
//!     is loaded by it) or a subfolder, deleting a child, deleting or
//!     renaming the folder, changing its permissions or owner;
//!   - each folder above: only what lets the path below be renamed or
//!     replaced (deleting a child, deleting or renaming the folder, changing
//!     its permissions or owner). Adding files there is harmless: `C:\`
//!     lets every signed-in user create folders.
//! - Deny entries are not credited: a deny that would have protected the
//!   object does not make an allow acceptable. This may refuse an install
//!   that is in fact safe, never the reverse.
//! - An access-allowed entry whose layout is not read here (object and
//!   compound entries, unknown types) is refused.
//!
//! Anything that cannot be established (a path that does not resolve, a
//! security API failure) refuses the launch too. The permissions are read
//! on Windows; elsewhere a service is never restricted by the product and
//! [`check_install`] accepts, while [`check_install_with`] (the walk) and
//! the policy are tested on every platform.

use std::path::{Path, PathBuf};

/// What a checked object is to the helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    /// The helper executable itself.
    File,
    /// The folder the helper is in (its DLL search directory).
    HelperDir,
    /// A folder above the helper's, up to the volume root.
    Ancestor,
}

/// An access-control entry, as far as the policy needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ace {
    pub kind: AceKind,
    /// The entry's `AceFlags` (inheritance bits).
    pub flags: u8,
    /// The access mask, generic rights included.
    pub mask: u32,
    /// The trustee's SID in string form (`S-1-5-…`); empty when not read.
    pub sid: String,
}

/// The kinds of access-control entries the policy tells apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AceKind {
    /// Grants `mask` to `sid` (`ACCESS_ALLOWED_ACE`, and its callback form).
    Allow,
    /// Denies, audits, labels or filters: grants nothing.
    NoGrant,
    /// An access-allowed entry of a layout not read here (object, compound)
    /// or an unknown type: its trustee and rights are unknown.
    Unreadable(u8),
}

/// The owner and access list of an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    /// The owner's SID in string form.
    pub owner: String,
    /// The access list; `None` for a NULL DACL (full access to everyone).
    pub dacl: Option<Vec<Ace>>,
}

/// `AceFlags`: the entry is only inherited by children, it does not apply
/// to the object it is on.
pub const INHERIT_ONLY_ACE: u8 = 0x08;

// File access rights (winnt.h). On a folder the first two are "add file"
// and "add subfolder".
pub const FILE_WRITE_DATA: u32 = 0x0000_0002;
pub const FILE_APPEND_DATA: u32 = 0x0000_0004;
pub const FILE_DELETE_CHILD: u32 = 0x0000_0040;
pub const DELETE: u32 = 0x0001_0000;
pub const WRITE_DAC: u32 = 0x0004_0000;
pub const WRITE_OWNER: u32 = 0x0008_0000;
pub const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
pub const GENERIC_ALL: u32 = 0x1000_0000;
pub const GENERIC_EXECUTE: u32 = 0x2000_0000;
pub const GENERIC_WRITE: u32 = 0x4000_0000;
pub const GENERIC_READ: u32 = 0x8000_0000;
/// What the generic rights stand for on files and folders.
const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
const FILE_GENERIC_READ: u32 = 0x0012_0089;
const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
const FILE_GENERIC_EXECUTE: u32 = 0x0012_00A0;

/// SYSTEM, Administrators, TrustedInstaller.
const TRUSTED_SIDS: [&str; 3] = [
    "S-1-5-18",
    "S-1-5-32-544",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

fn trusted(sid: &str) -> bool {
    TRUSTED_SIDS.iter().any(|t| t.eq_ignore_ascii_case(sid))
}

/// `mask` with its generic rights replaced by the file rights they map to.
pub fn map_generic(mask: u32) -> u32 {
    let mut out = mask & !(GENERIC_ALL | GENERIC_EXECUTE | GENERIC_WRITE | GENERIC_READ);
    for (generic, specific) in [
        (GENERIC_ALL, FILE_ALL_ACCESS),
        (GENERIC_EXECUTE, FILE_GENERIC_EXECUTE),
        (GENERIC_WRITE, FILE_GENERIC_WRITE),
        (GENERIC_READ, FILE_GENERIC_READ),
    ] {
        if mask & generic != 0 {
            out |= specific;
        }
    }
    out
}

/// The rights an untrusted account must not hold on an object of `kind`,
/// after [`map_generic`]. `MAXIMUM_ALLOWED` means nothing in a stored entry;
/// one that carries it is not understood, so it counts.
fn dangerous(kind: ObjectKind) -> u32 {
    let rename_or_replace = FILE_DELETE_CHILD | DELETE | WRITE_DAC | WRITE_OWNER | MAXIMUM_ALLOWED;
    match kind {
        ObjectKind::File => {
            FILE_WRITE_DATA | FILE_APPEND_DATA | DELETE | WRITE_DAC | WRITE_OWNER | MAXIMUM_ALLOWED
        }
        ObjectKind::HelperDir => rename_or_replace | FILE_WRITE_DATA | FILE_APPEND_DATA,
        ObjectKind::Ancestor => rename_or_replace,
    }
}

/// The names of the dangerous rights in `mask`, for the status message.
fn right_names(kind: ObjectKind, mask: u32) -> String {
    let (write, append) = match kind {
        ObjectKind::File => ("write", "append"),
        _ => ("add files", "add folders"),
    };
    [
        (FILE_WRITE_DATA, write),
        (FILE_APPEND_DATA, append),
        (FILE_DELETE_CHILD, "delete its contents"),
        (DELETE, "delete or rename"),
        (WRITE_DAC, "change permissions"),
        (WRITE_OWNER, "take ownership"),
        (MAXIMUM_ALLOWED, "maximum allowed"),
    ]
    .iter()
    .filter(|(bit, _)| mask & bit != 0)
    .map(|(_, name)| *name)
    .collect::<Vec<_>>()
    .join(", ")
}

/// A SID with its account name when it is a well-known one.
fn account(sid: &str) -> String {
    let name = match sid {
        "S-1-1-0" => "Everyone",
        "S-1-3-0" => "CREATOR OWNER",
        "S-1-5-11" => "Authenticated Users",
        "S-1-5-32-545" => "Users",
        "S-1-5-32-546" => "Guests",
        "S-1-5-4" => "INTERACTIVE",
        _ => return sid.to_string(),
    };
    format!("{name} ({sid})")
}

/// `path` as a user writes it: without the `\\?\` prefix of a canonical
/// local Windows path.
pub fn display_path(path: &Path) -> String {
    let shown = path.display().to_string();
    match shown.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => rest.to_string(),
        _ => shown,
    }
}

/// Whether an object of `kind` with this owner and access list (`what`
/// names it) is safe from everyone but trusted accounts; the error says why
/// not.
pub fn check_descriptor(
    kind: ObjectKind,
    what: &str,
    descriptor: &Descriptor,
) -> Result<(), String> {
    if !trusted(&descriptor.owner) {
        return Err(format!(
            "'{what}' is owned by {}, not by an administrator",
            account(&descriptor.owner)
        ));
    }
    let Some(dacl) = &descriptor.dacl else {
        return Err(format!(
            "'{what}' has no access list, which gives everyone full access"
        ));
    };
    let bad = dangerous(kind);
    for ace in dacl {
        if ace.flags & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        match ace.kind {
            AceKind::NoGrant => {}
            AceKind::Unreadable(ty) => {
                return Err(format!(
                    "'{what}' has an access entry of a kind this check does not read (type {ty})"
                ));
            }
            AceKind::Allow => {
                let granted = map_generic(ace.mask) & bad;
                if granted != 0 && !trusted(&ace.sid) {
                    return Err(format!(
                        "'{what}' lets {} {}",
                        account(&ace.sid),
                        right_names(kind, granted)
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The canonical path of `helper` if it is a file of its own folder: the
/// canonical form of `helper`'s folder joined with its name. A `helper`
/// that is a link to a file elsewhere (a symbolic link placed in the
/// installation folder, say) is refused, so whatever the checks below
/// accept is the installation's own file, not some other executable the
/// link selects.
pub fn local_sibling(helper: &Path) -> Result<PathBuf, String> {
    let resolve = |path: &Path| {
        std::fs::canonicalize(path)
            .map_err(|e| format!("'{}' cannot be resolved: {e}", display_path(path)))
    };
    let (Some(dir), Some(name)) = (helper.parent(), helper.file_name()) else {
        return Err(format!("'{}' has no folder", display_path(helper)));
    };
    let expected = resolve(dir)?.join(name);
    let canonical = resolve(helper)?;
    if canonical != expected {
        return Err(format!(
            "'{}' leads to '{}': a service only starts the helper file in its own \
             installation folder",
            display_path(helper),
            display_path(&canonical)
        ));
    }
    Ok(canonical)
}

/// Check the installed `helper` with the security descriptors `read`: it
/// must be a file of its own folder ([`local_sibling`]); then the file, its
/// folder and each folder above up to the root are checked, both as
/// written (`helper`'s folder may be reached through a junction, whose
/// entry lives in the folders on that path) and as resolved. Returns the
/// canonical path, the one to launch.
pub fn check_install_with(
    helper: &Path,
    read: &dyn Fn(&Path) -> Result<Descriptor, String>,
) -> Result<PathBuf, String> {
    let canonical = local_sibling(helper)?;
    let mut objects: Vec<(ObjectKind, &Path)> = vec![(ObjectKind::File, canonical.as_path())];
    for dir in [canonical.parent(), helper.parent()].into_iter().flatten() {
        objects.push((ObjectKind::HelperDir, dir));
        objects.extend(dir.ancestors().skip(1).map(|a| (ObjectKind::Ancestor, a)));
    }
    // The written and resolved chains share most folders, spelled with and
    // without the `\\?\` prefix (and, on Windows, in any case): each folder
    // is read once.
    let key = |path: &Path| {
        let shown = display_path(path);
        if cfg!(windows) {
            shown.to_lowercase()
        } else {
            shown
        }
    };
    let mut seen: Vec<String> = Vec::with_capacity(objects.len());
    for (kind, path) in objects {
        let key = key(path);
        if path.as_os_str().is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let what = display_path(path);
        let descriptor =
            read(path).map_err(|e| format!("the permissions of '{what}' cannot be read: {e}"))?;
        check_descriptor(kind, &what, &descriptor)?;
    }
    Ok(canonical)
}

/// [`check_install_with`] the platform's security descriptors. Only Windows
/// has them; elsewhere only [`local_sibling`] is checked (the service mode
/// that calls this is Windows-only).
pub fn check_install(helper: &Path) -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        check_install_with(helper, &windows::read_descriptor)
    }
    #[cfg(not(windows))]
    {
        local_sibling(helper)
    }
}

#[cfg(windows)]
mod windows {
    use super::{Ace, AceKind, Descriptor};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID,
    };

    /// Frees a `LocalAlloc`ed block when dropped.
    struct Local(*mut core::ffi::c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the pointer came from an API that documents
                // `LocalFree` as its deallocator, and is freed once.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    /// The SID at `sid` in string form.
    ///
    /// # Safety
    /// `sid` must point to a valid SID.
    unsafe fn sid_string(sid: PSID) -> Result<String, String> {
        let mut text: *mut u16 = null_mut();
        // SAFETY: `sid` is valid (caller); `text` receives a LocalAlloc'ed
        // NUL-terminated string, freed by the guard.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let _guard = Local(text.cast());
        let mut len = 0;
        // SAFETY: the string is NUL-terminated.
        while unsafe { *text.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `len` u16s were just read from it.
        Ok(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(text, len)
        }))
    }

    /// The owner and access list of the file or folder at `path`.
    pub fn read_descriptor(path: &Path) -> Result<Descriptor, String> {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut owner: PSID = null_mut();
        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `wide` is NUL-terminated; the out pointers are valid. The
        // owner and DACL point into `sd`, freed by the guard after use.
        let err = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(err as i32).to_string());
        }
        let _guard = Local(sd);
        if owner.is_null() {
            return Err("no owner".into());
        }
        // SAFETY: a non-null owner from the call is a valid SID in `sd`.
        let owner = unsafe { sid_string(owner) }?;
        if dacl.is_null() {
            return Ok(Descriptor { owner, dacl: None });
        }
        // SAFETY: a non-null DACL from the call is a valid ACL in `sd`.
        let count = unsafe { (*dacl).AceCount };
        let mut aces = Vec::with_capacity(usize::from(count));
        for index in 0..count {
            let mut ace: *mut core::ffi::c_void = null_mut();
            // SAFETY: `index` < AceCount of a valid ACL.
            if unsafe { GetAce(dacl, u32::from(index), &mut ace) } == 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            // SAFETY: every ACE starts with an ACE_HEADER.
            let header = unsafe { *(ace as *const ACE_HEADER) };
            let kind = match header.AceType {
                // ACCESS_ALLOWED_ACE_TYPE, ACCESS_ALLOWED_CALLBACK_ACE_TYPE:
                // header, mask, then the SID.
                0x00 | 0x09 => AceKind::Allow,
                // Denied, audit and alarm entries (plain, object and
                // callback forms), mandatory label, resource attribute,
                // scoped policy, process trust label, access filter.
                0x01..=0x03 | 0x06..=0x08 | 0x0A | 0x0C..=0x15 => AceKind::NoGrant,
                // Compound and object allowed entries; unknown types.
                other => AceKind::Unreadable(other),
            };
            let (mask, sid) = if kind == AceKind::Allow {
                let base = ace.cast::<u8>();
                // SAFETY: an access-allowed ACE is header (4 bytes), mask
                // (4 bytes), then the SID.
                let mask = unsafe { base.add(4).cast::<u32>().read_unaligned() };
                // SAFETY: as above; the SID is valid within the ACE.
                let sid = unsafe { sid_string(base.add(8).cast()) }?;
                (mask, sid)
            } else {
                (0, String::new())
            };
            aces.push(Ace {
                kind,
                flags: header.AceFlags,
                mask,
                sid,
            });
        }
        Ok(Descriptor {
            owner,
            dacl: Some(aces),
        })
    }

    #[cfg(test)]
    mod tests {
        /// The real API reads this test binary's descriptor (Windows, or
        /// Wine).
        #[test]
        fn reads_the_descriptor_of_a_real_file() {
            let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
            let descriptor = super::read_descriptor(&exe).unwrap();
            assert!(descriptor.owner.starts_with("S-1-"), "{descriptor:?}");
            let dir = super::read_descriptor(exe.parent().unwrap()).unwrap();
            assert!(dir.owner.starts_with("S-1-"), "{dir:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYSTEM: &str = "S-1-5-18";
    const ADMINS: &str = "S-1-5-32-544";
    const INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
    const USERS: &str = "S-1-5-32-545";
    const AUTHENTICATED: &str = "S-1-5-11";
    const SOMEONE: &str = "S-1-5-21-1-2-3-1001";
    /// FILE_GENERIC_READ | FILE_GENERIC_EXECUTE: what Users get.
    const READ_EXECUTE: u32 = 0x0012_00A9;

    fn allow(sid: &str, mask: u32) -> Ace {
        Ace {
            kind: AceKind::Allow,
            flags: 0,
            mask,
            sid: sid.into(),
        }
    }

    /// Program Files as installed: TrustedInstaller owns it, the trusted
    /// accounts may change it, Users may read and run.
    fn protected() -> Descriptor {
        Descriptor {
            owner: INSTALLER.into(),
            dacl: Some(vec![
                allow(INSTALLER, FILE_ALL_ACCESS),
                allow(SYSTEM, 0x0013_01BF),
                allow(ADMINS, GENERIC_ALL),
                allow(USERS, READ_EXECUTE),
            ]),
        }
    }

    fn with(ace: Ace) -> Descriptor {
        let mut d = protected();
        d.dacl.as_mut().unwrap().push(ace);
        d
    }

    const KINDS: [ObjectKind; 3] = [
        ObjectKind::File,
        ObjectKind::HelperDir,
        ObjectKind::Ancestor,
    ];

    #[test]
    fn a_trusted_only_dacl_is_accepted() {
        for kind in KINDS {
            assert_eq!(check_descriptor(kind, "x", &protected()), Ok(()));
        }
        // An empty list: only the (trusted) owner has access.
        let empty = Descriptor {
            owner: ADMINS.into(),
            dacl: Some(vec![]),
        };
        assert_eq!(check_descriptor(ObjectKind::File, "x", &empty), Ok(()));
    }

    #[test]
    fn users_who_may_add_files_to_the_helper_dir_are_refused() {
        let d = with(allow(USERS, FILE_WRITE_DATA));
        let refused = check_descriptor(ObjectKind::HelperDir, r"C:\Apps\Omni", &d).unwrap_err();
        assert!(
            refused.contains(r"C:\Apps\Omni")
                && refused.contains("Users")
                && refused.contains("add files"),
            "{refused}"
        );
        for mask in [
            FILE_APPEND_DATA,
            FILE_DELETE_CHILD,
            DELETE,
            WRITE_DAC,
            WRITE_OWNER,
        ] {
            assert!(
                check_descriptor(ObjectKind::HelperDir, "x", &with(allow(USERS, mask))).is_err()
            );
        }
    }

    #[test]
    fn anyone_who_may_change_the_file_is_refused() {
        for mask in [
            FILE_WRITE_DATA,
            FILE_APPEND_DATA,
            DELETE,
            WRITE_DAC,
            WRITE_OWNER,
        ] {
            let refused = check_descriptor(ObjectKind::File, "x", &with(allow(SOMEONE, mask)));
            assert!(refused.is_err_and(|e| e.contains(SOMEONE)), "{mask:#x}");
        }
        // Reading and running is fine.
        assert!(
            check_descriptor(ObjectKind::File, "x", &with(allow(SOMEONE, READ_EXECUTE))).is_ok()
        );
    }

    /// `C:\` lets every signed-in user create folders: harmless above the
    /// helper's folder; deleting a child there is not.
    #[test]
    fn ancestors_only_refuse_what_renames_or_replaces_the_path_below() {
        let create_folders = with(allow(AUTHENTICATED, FILE_APPEND_DATA | FILE_WRITE_DATA));
        assert!(check_descriptor(ObjectKind::Ancestor, "C:", &create_folders).is_ok());
        assert!(check_descriptor(ObjectKind::HelperDir, "C:", &create_folders).is_err());
        for mask in [FILE_DELETE_CHILD, DELETE, WRITE_DAC, WRITE_OWNER] {
            assert!(
                check_descriptor(ObjectKind::Ancestor, "x", &with(allow(AUTHENTICATED, mask)))
                    .is_err(),
                "{mask:#x}"
            );
        }
    }

    #[test]
    fn an_untrusted_owner_is_refused() {
        let mut d = protected();
        d.owner = SOMEONE.into();
        for kind in KINDS {
            let refused = check_descriptor(kind, "x", &d).unwrap_err();
            assert!(
                refused.contains("owned by") && refused.contains(SOMEONE),
                "{refused}"
            );
        }
        for owner in [SYSTEM, ADMINS, INSTALLER] {
            d.owner = owner.into();
            assert!(check_descriptor(ObjectKind::File, "x", &d).is_ok());
        }
    }

    /// CREATOR OWNER and Users' "modify" on Program Files apply to what is
    /// created below, not to the folder.
    #[test]
    fn inherit_only_entries_are_ignored() {
        let mut ace = allow("S-1-3-0", GENERIC_ALL);
        ace.flags = INHERIT_ONLY_ACE | 0x03;
        assert!(check_descriptor(ObjectKind::HelperDir, "x", &with(ace.clone())).is_ok());
        // Inherited (applied) without INHERIT_ONLY: refused.
        ace.flags = 0x10 | 0x03;
        assert!(check_descriptor(ObjectKind::HelperDir, "x", &with(ace)).is_err());
    }

    #[test]
    fn a_null_dacl_is_refused() {
        let d = Descriptor {
            owner: ADMINS.into(),
            dacl: None,
        };
        for kind in KINDS {
            let refused = check_descriptor(kind, "x", &d).unwrap_err();
            assert!(refused.contains("full access"), "{refused}");
        }
    }

    #[test]
    fn generic_rights_are_mapped() {
        assert_eq!(map_generic(GENERIC_ALL), FILE_ALL_ACCESS);
        assert_eq!(
            map_generic(GENERIC_WRITE | DELETE),
            FILE_GENERIC_WRITE | DELETE
        );
        // GENERIC_WRITE: writes the file, adds to a folder, but renames or
        // replaces nothing above.
        let w = with(allow(USERS, GENERIC_WRITE));
        assert!(check_descriptor(ObjectKind::File, "x", &w).is_err());
        assert!(check_descriptor(ObjectKind::HelperDir, "x", &w).is_err());
        assert!(check_descriptor(ObjectKind::Ancestor, "x", &w).is_ok());
        // GENERIC_ALL: everything, everywhere.
        let all = with(allow(USERS, GENERIC_ALL));
        for kind in KINDS {
            assert!(check_descriptor(kind, "x", &all).is_err());
        }
        // GENERIC_READ | GENERIC_EXECUTE: nothing.
        let rx = with(allow(USERS, GENERIC_READ | GENERIC_EXECUTE));
        for kind in KINDS {
            assert!(check_descriptor(kind, "x", &rx).is_ok());
        }
    }

    /// Deny entries are not credited; entries of unknown layout refuse.
    #[test]
    fn deny_entries_are_not_credited_and_unreadable_allows_refuse() {
        let mut d = with(allow(USERS, FILE_WRITE_DATA));
        d.dacl.as_mut().unwrap().insert(
            0,
            Ace {
                kind: AceKind::NoGrant,
                flags: 0,
                mask: FILE_WRITE_DATA,
                sid: USERS.into(),
            },
        );
        assert!(check_descriptor(ObjectKind::File, "x", &d).is_err());
        let unread = with(Ace {
            kind: AceKind::Unreadable(5),
            flags: 0,
            mask: 0,
            sid: String::new(),
        });
        assert!(check_descriptor(ObjectKind::Ancestor, "x", &unread).is_err());
    }

    #[test]
    fn canonical_windows_paths_are_shown_without_their_prefix() {
        assert_eq!(
            display_path(Path::new(r"\\?\C:\Program Files\Omniphony")),
            r"C:\Program Files\Omniphony"
        );
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\server\share")),
            r"\\?\UNC\server\share"
        );
        assert_eq!(display_path(Path::new("/opt/omniphony")), "/opt/omniphony");
    }

    /// The walk checks the canonical file as a file, its folder as the
    /// helper's, every folder above as an ancestor, and stops at the first
    /// refusal or read failure.
    #[test]
    fn the_walk_checks_the_file_its_folder_and_every_ancestor() {
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join("orender-tracker-protection-walk");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("helper");
        std::fs::write(&file, b"").unwrap();
        let canonical = file.canonicalize().unwrap();
        let canonical_dir = canonical.parent().unwrap().to_path_buf();

        let seen = std::cell::RefCell::new(Vec::new());
        let record = |path: &Path| {
            seen.borrow_mut().push(path.to_path_buf());
            Ok(protected())
        };
        assert_eq!(check_install_with(&file, &record), Ok(canonical.clone()));
        let expected: Vec<PathBuf> = canonical.ancestors().map(Path::to_path_buf).collect();
        assert_eq!(*seen.borrow(), expected);

        // Users may add a file beside the helper: refused, naming the folder.
        let lax_dir = |path: &Path| {
            if path == canonical_dir {
                Ok(with(allow(USERS, FILE_WRITE_DATA)))
            } else {
                Ok(protected())
            }
        };
        let refused = check_install_with(&file, &lax_dir).unwrap_err();
        assert!(
            refused.contains(&display_path(&canonical_dir)) && refused.contains("add files"),
            "{refused}"
        );
        // The same right on the root is harmless.
        let root = canonical.ancestors().last().unwrap().to_path_buf();
        let lax_root = |path: &Path| {
            if path == root {
                Ok(with(allow(AUTHENTICATED, FILE_APPEND_DATA)))
            } else {
                Ok(protected())
            }
        };
        assert!(check_install_with(&file, &lax_root).is_ok());
        // A descriptor that cannot be read refuses, naming the object.
        let failing = |path: &Path| {
            if path == root {
                Err("access denied".to_string())
            } else {
                Ok(protected())
            }
        };
        let refused = check_install_with(&file, &failing).unwrap_err();
        assert!(
            refused.contains("cannot be read") && refused.contains("access denied"),
            "{refused}"
        );
        // A file that does not resolve is refused before anything is read.
        let missing = dir.join("absent");
        assert!(
            check_install_with(&missing, &|_| -> Result<Descriptor, String> {
                panic!("nothing to read")
            })
            .is_err()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A link in the installation folder to an executable elsewhere is
    /// refused before any permission is read.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_elsewhere_is_refused() {
        let root = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join("orender-tracker-protection-link");
        let _ = std::fs::remove_dir_all(&root);
        let (install, elsewhere) = (root.join("install"), root.join("elsewhere"));
        std::fs::create_dir_all(&install).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let target = elsewhere.join("tool");
        std::fs::write(&target, b"").unwrap();
        let helper = install.join("omniphony-tracker");
        std::os::unix::fs::symlink(&target, &helper).unwrap();
        let read_nothing = |_: &Path| -> Result<Descriptor, String> { panic!("read") };
        let refused = check_install_with(&helper, &read_nothing).unwrap_err();
        assert!(refused.contains("own installation folder"), "{refused}");

        // Even to another file of the same folder: only the file itself.
        std::fs::remove_file(&helper).unwrap();
        let other = install.join("tracker-other");
        std::fs::write(&other, b"").unwrap();
        std::os::unix::fs::symlink(&other, &helper).unwrap();
        assert!(local_sibling(&helper).is_err());
        // The file itself, reached through a linked folder, is accepted.
        std::fs::remove_file(&helper).unwrap();
        std::fs::write(&helper, b"").unwrap();
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&install, &alias).unwrap();
        assert_eq!(
            local_sibling(&alias.join("omniphony-tracker")).unwrap(),
            helper.canonicalize().unwrap()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
