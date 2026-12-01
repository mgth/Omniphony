//! Whether a file another account could have written is about to be trusted:
//! loaded as native code, or read as the engine's input.
//!
//! Opening a library runs its code (constructors, `DllMain`) before any check
//! of what it is, so what is refused must be refused before it is opened.

use std::io;
use std::path::Path;

/// Why the library at `path` must not be loaded, or `None` when it may:
///
/// - on Windows, a file reached over the network (a UNC path, a mapped drive,
///   a device namespace path): loading it runs another machine's code, and
///   the SMB connection hands that machine the user's NTLM credentials;
/// - on Unix, a file another user could have written: owned by neither root
///   nor this user, writable by every user or by a group that is not shown
///   to be its owner's alone ([`shared_group_write`]), or in a folder every user or such
///   a group may write without the sticky bit (a planted `/tmp/x.so` belongs
///   to whoever planted it).
///
/// The path as given is judged first, on its spelling and its drive alone
/// ([`is_network_path`]): nothing may ask the share anything, not even
/// whether the file exists, since the question is already a connection to
/// that machine. It is then resolved (symbolic links, `..`), so what is
/// judged is the file that would be opened. An error when it cannot be
/// resolved.
pub fn untrusted_library_reason(path: &Path) -> io::Result<Option<String>> {
    if is_network_path(path) {
        return Ok(Some(NETWORK_REASON.into()));
    }
    let canonical = std::fs::canonicalize(path)?;
    if is_network_path(&canonical) {
        return Ok(Some(NETWORK_REASON.into()));
    }
    let meta = std::fs::metadata(&canonical)?;
    if !meta.is_file() {
        return Ok(Some("not a regular file".into()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Some(reason) = foreign_owner(&meta) {
            return Ok(Some(reason));
        }
        if meta.mode() & 0o002 != 0 {
            return Ok(Some("writable by every user".into()));
        }
        if let Some(gid) = shared_group_write(&meta) {
            return Ok(Some(format!(
                "writable by group {gid}, which is not known to be its owner's alone \
                 (chmod g-w {})",
                canonical.display()
            )));
        }
        if let Some(dir) = canonical.parent() {
            let dir_meta = std::fs::metadata(dir)?;
            // The sticky bit keeps a file to its owner in a shared folder.
            if dir_meta.mode() & 0o1000 == 0 {
                if dir_meta.mode() & 0o002 != 0 {
                    return Ok(Some(format!(
                        "in {}, a folder every user may write",
                        dir.display()
                    )));
                }
                if let Some(gid) = shared_group_write(&dir_meta) {
                    return Ok(Some(format!(
                        "in {dir}, a folder group {gid} may write, which is not known to be \
                         its owner's alone (chmod g-w {dir})",
                        dir = dir.display()
                    )));
                }
            }
        }
    }
    Ok(None)
}

const NETWORK_REASON: &str =
    "a library on another machine is never loaded (network paths are refused)";

/// The group whose members may write the file or folder `meta` describes,
/// unless that group is shown to be one account's alone: `None` when the
/// group has no write access, or is private ([`group_is_private`]) to root
/// (group 0) or to this user (their own group, on a file of theirs: a
/// user-private group and a umask of 002 make every build output `0775`).
///
/// Group write access is refused by default: a group that cannot be shown
/// private counts as shared, whoever is in it today. A primary group several
/// accounts share (`users`, `staff`) is every member's way to replace the
/// library.
#[cfg(unix)]
pub fn shared_group_write(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    if meta.mode() & 0o020 == 0 {
        return None;
    }
    let gid = meta.gid();
    // SAFETY: neither call has preconditions, and neither can fail.
    let (me, my_group) = unsafe { (libc::geteuid(), libc::getegid()) };
    let sole_account = if gid == 0 {
        Some(0)
    } else if meta.uid() == me && gid == my_group {
        Some(me)
    } else {
        None
    };
    let private = sole_account.is_some_and(|uid| {
        let (Some(user), Some((group, members))) = (user_name(uid), group_entry(gid)) else {
            return false;
        };
        // Every account must be in `/etc/passwd` for it to show who has the
        // group as primary: with a directory behind (LDAP, sssd, NIS) it
        // does not, and nothing then shows the group private.
        let nsswitch = std::fs::read_to_string("/etc/nsswitch.conf").ok();
        if !accounts_are_all_local(nsswitch.as_deref()) {
            return false;
        }
        // Unreadable: nothing shows the group private either.
        let Ok(passwd) = std::fs::read_to_string("/etc/passwd") else {
            return false;
        };
        group_is_private(&user, gid, &group, &members, &passwd)
    });
    (!private).then_some(gid)
}

/// Whether group `gid`, named `group` with the supplementary `members` its
/// entry lists, is the account `user`'s alone:
///
/// - it carries the account's own name, the convention of user-private
///   groups (`root`'s is `root`): a group named `users` or `staff` is
///   shared by design, whoever is in it today;
/// - its entry lists no member but that account;
/// - no other account of `passwd` (the text of `/etc/passwd`) has it as its
///   primary group, which the group's entry does not show.
///
/// Accounts that only a network directory knows (LDAP, sssd) are not in
/// `/etc/passwd`: this answer only stands where [`accounts_are_all_local`]
/// does.
#[cfg(unix)]
fn group_is_private(user: &str, gid: u32, group: &str, members: &[String], passwd: &str) -> bool {
    if group != user || members.iter().any(|member| member != user) {
        return false;
    }
    !passwd.lines().any(|line| {
        let mut fields = line.split(':');
        let name = fields.next().unwrap_or("");
        // name:password:uid:gid:…
        let primary = fields.nth(2).and_then(|g| g.trim().parse::<u32>().ok());
        primary == Some(gid) && name != user && !name.starts_with('#') && !name.is_empty()
    })
}

/// Whether every account of this machine is listed in `/etc/passwd`, from
/// the text of `/etc/nsswitch.conf` (`None` when there is no such file):
/// its `passwd` line names nothing but local sources. `sss`, `ldap`, `nis`,
/// `winbind`, `compat` or anything unknown is a directory whose accounts
/// that file does not show, and the answer is then no. So is it when the
/// line is missing, and without the file anywhere but on Linux (where the C
/// library then reads the local files only): macOS keeps its accounts in a
/// directory service of its own.
///
/// `systemd` is local too: its accounts (homed, dynamic users) each come
/// with a group of their own.
#[cfg(unix)]
fn accounts_are_all_local(nsswitch: Option<&str>) -> bool {
    let Some(text) = nsswitch else {
        return cfg!(target_os = "linux");
    };
    let sources = text.lines().find_map(|line| {
        let line = line.split('#').next().unwrap_or("").trim();
        line.strip_prefix("passwd:")
    });
    let Some(sources) = sources else {
        return false;
    };
    let mut any = false;
    for source in sources.split_whitespace() {
        // `[NOTFOUND=return]` and the like are actions, not sources.
        if source.starts_with('[') || source.ends_with(']') {
            continue;
        }
        if !matches!(source, "files" | "systemd" | "mymachines" | "myhostname") {
            return false;
        }
        any = true;
    }
    any
}

/// The login name of `uid`, through the system's own lookup.
#[cfg(unix)]
fn user_name(uid: u32) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: an all-zero passwd is a valid value for the call to fill.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call, and `buf` for its length.
    let rc = unsafe { libc::getpwuid_r(uid, &mut entry, buf.as_mut_ptr(), buf.len(), &mut found) };
    if rc != 0 || found.is_null() {
        return None;
    }
    // SAFETY: on success `pw_name` is a NUL-terminated string inside `buf`.
    Some(
        unsafe { std::ffi::CStr::from_ptr(entry.pw_name) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// The name of group `gid` and the members its entry lists (supplementary
/// members only: an account's primary group is in its passwd entry).
#[cfg(unix)]
fn group_entry(gid: u32) -> Option<(String, Vec<String>)> {
    // Grown when the entry does not fit: a group can list many members.
    let mut buf = vec![0 as libc::c_char; 4096];
    loop {
        // SAFETY: an all-zero group is a valid value for the call to fill.
        let mut entry: libc::group = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::group = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call, and `buf` for its length.
        let rc =
            unsafe { libc::getgrgid_r(gid, &mut entry, buf.as_mut_ptr(), buf.len(), &mut found) };
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 4, 0);
            continue;
        }
        if rc != 0 || found.is_null() {
            return None;
        }
        // SAFETY: on success the name and the NULL-terminated member list
        // are NUL-terminated strings inside `buf`.
        unsafe {
            let name = std::ffi::CStr::from_ptr(entry.gr_name)
                .to_string_lossy()
                .into_owned();
            let mut members = Vec::new();
            let mut member = entry.gr_mem;
            while !member.is_null() && !(*member).is_null() {
                members.push(
                    std::ffi::CStr::from_ptr(*member)
                        .to_string_lossy()
                        .into_owned(),
                );
                member = member.add(1);
            }
            return Some((name, members));
        }
    }
}

/// Why a file is not this user's to trust, on its ownership alone: owned by
/// neither root nor the effective user. `None` when it is.
#[cfg(unix)]
pub fn foreign_owner(meta: &std::fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    (meta.uid() != 0 && meta.uid() != me)
        .then(|| format!("owned by another user (uid {})", meta.uid()))
}

/// Whether `path` names a file through the network or a device namespace:
/// `\\server\share\…`, `\\?\UNC\server\share\…`, `\\.\…`, or a drive letter
/// mapped to a share. Always `false` off Windows, where such paths do not
/// exist.
///
/// Answered without touching the file or its share: from the spelling of the
/// path, and for a drive letter from what the system already knows of the
/// drive. Callers rely on that to refuse a network path before any access
/// (`exists`, `is_file`, `read_dir`, `canonicalize`), which would connect to
/// the server, wait on it, and offer it the user's credentials.
pub fn is_network_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            return match prefix.kind() {
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..) => true,
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => is_remote_drive(letter),
                Prefix::Verbatim(..) => false,
            };
        }
        false
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Whether drive `letter` (ASCII) is a mapped network drive. The drive's
/// type is the system's own record of it: no request goes to the share.
#[cfg(windows)]
fn is_remote_drive(letter: u8) -> bool {
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::core::PCWSTR;
    const DRIVE_REMOTE: u32 = 4;
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a NUL-terminated UTF-16 string that outlives the call.
    unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_REMOTE }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A network path is refused on its spelling: the check answers for a
    /// server that does not exist, at once, where resolving the path first
    /// would have waited on the name lookup and the connection.
    #[cfg(windows)]
    #[test]
    fn a_network_library_is_refused_before_the_share_is_asked() {
        let started = std::time::Instant::now();
        let reason = untrusted_library_reason(Path::new(
            r"\\omniphony-no-such-host.invalid\share\x_bridge.dll",
        ))
        .expect("refused, not looked up")
        .expect("a network path");
        assert!(reason.contains("network"), "{reason}");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "the share was asked: {:?}",
            started.elapsed()
        );
    }

    /// A group is private to an account by its name, its listed members and
    /// the primary groups of the other accounts: never on being the
    /// account's primary group alone.
    #[cfg(unix)]
    #[test]
    fn a_shared_primary_group_is_not_private() {
        let passwd = "root:x:0:0::/root:/bin/sh\nme:x:1000:1000::/home/me:/bin/sh\n\
                      other:x:1001:1001::/home/other:/bin/sh\n";
        assert!(group_is_private("me", 1000, "me", &[], passwd));
        assert!(group_is_private("me", 1000, "me", &["me".into()], passwd));
        assert!(group_is_private("root", 0, "root", &[], passwd));
        // Another account listed in the group.
        assert!(!group_is_private(
            "me",
            1000,
            "me",
            &["other".into()],
            passwd
        ));
        // Another account with the same primary group.
        let shared = "me:x:1000:100::/home/me:/bin/sh\nother:x:1001:100::/home/other:/bin/sh\n";
        assert!(!group_is_private("me", 100, "me", &[], shared));
        // A group that is shared by its very name, alone in it or not.
        assert!(!group_is_private("me", 100, "users", &[], passwd));
        assert!(!group_is_private("me", 20, "staff", &[], passwd));
        // wheel as group 0 (BSD, macOS): the administrators'.
        assert!(!group_is_private(
            "root",
            0,
            "wheel",
            &["admin".into()],
            passwd
        ));
    }

    /// With a directory behind the accounts, `/etc/passwd` does not show who
    /// shares a primary group: nothing is taken for private then.
    #[cfg(unix)]
    #[test]
    fn a_directory_of_accounts_means_no_group_is_known_private() {
        for local in [
            "passwd: files systemd\ngroup: files sss\n",
            "# comment\npasswd:     files\n",
            "passwd: files [NOTFOUND=return] systemd # trailing\n",
            "passwd: files mymachines systemd\n",
        ] {
            assert!(accounts_are_all_local(Some(local)), "{local}");
        }
        for directory in [
            "passwd: files sss systemd\n",
            "passwd: files ldap\n",
            "passwd: compat\n",
            "passwd: files winbind\n",
            "passwd:\n",
            "group: files\n",
            "",
        ] {
            assert!(!accounts_are_all_local(Some(directory)), "{directory:?}");
        }
        assert_eq!(accounts_are_all_local(None), cfg!(target_os = "linux"));
    }

    /// Group write access counts as another account's, unless the group is
    /// shown to be root's or the owner's alone.
    #[cfg(unix)]
    #[test]
    fn a_library_a_group_could_have_written_is_refused() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("sys-trust-group-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let lib = dir.join("x_bridge.so");
        std::fs::write(&lib, b"x").unwrap();

        // This user's file, this user's group: a umask of 002, nobody else.
        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o775)).unwrap();
        let (me, my_group) = unsafe { (libc::geteuid(), libc::getegid()) };
        // Accepted exactly when that group is shown private (it is, on a
        // machine with user-private groups; a shared `users` is not).
        let meta = std::fs::metadata(&lib).unwrap();
        assert_eq!(
            untrusted_library_reason(&lib).unwrap().is_none(),
            shared_group_write(&meta).is_none()
        );
        if meta.gid() == my_group {
            let private =
                user_name(me)
                    .zip(group_entry(my_group))
                    .is_some_and(|(user, (group, members))| {
                        let nsswitch = std::fs::read_to_string("/etc/nsswitch.conf").ok();
                        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
                        accounts_are_all_local(nsswitch.as_deref())
                            && group_is_private(&user, my_group, &group, &members, &passwd)
                    });
            assert_eq!(shared_group_write(&meta).is_none(), private);
        }

        // Another group: one this user belongs to besides their own, or any
        // group at all for root. Without either, the case cannot be made.
        let mut groups = [0 as libc::gid_t; 64];
        let n = unsafe { libc::getgroups(groups.len() as i32, groups.as_mut_ptr()) };
        let other = if me == 0 {
            Some(65534)
        } else {
            groups[..n.max(0) as usize]
                .iter()
                .copied()
                .find(|&g| g != my_group && g != 0)
        };
        if let Some(other) = other {
            let c = std::ffi::CString::new(lib.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::chown(c.as_ptr(), me, other) }, 0);
            let reason = untrusted_library_reason(&lib)
                .unwrap()
                .expect("group-writable");
            assert!(reason.contains(&format!("group {other}")), "{reason}");
            // Without the write bit the group does not matter.
            std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(untrusted_library_reason(&lib).unwrap(), None);

            // The same for the folder: a member could replace the file.
            let d = std::ffi::CString::new(dir.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::chown(d.as_ptr(), me, other) }, 0);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
            let reason = untrusted_library_reason(&lib)
                .unwrap()
                .expect("group-writable folder");
            assert!(reason.contains("folder"), "{reason}");
            // Sticky: only a file's owner replaces it there.
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1775)).unwrap();
            assert_eq!(untrusted_library_reason(&lib).unwrap(), None);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn network_paths_are_recognised() {
        for network in [
            r"\\attacker\share\x_bridge.dll",
            r"\\?\UNC\attacker\share\x_bridge.dll",
            r"\\.\pipe\x",
        ] {
            assert!(is_network_path(Path::new(network)), "{network}");
        }
        for local in [
            r"C:\Program Files\Omniphony\x_bridge.dll",
            r"\\?\C:\x_bridge.dll",
            r"x_bridge.dll",
        ] {
            assert!(!is_network_path(Path::new(local)), "{local}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_library_anyone_could_have_written_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sys-trust-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let lib = dir.join("x_bridge.so");
        std::fs::write(&lib, b"x").unwrap();
        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(untrusted_library_reason(&lib).unwrap(), None);

        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o757)).unwrap();
        let reason = untrusted_library_reason(&lib)
            .unwrap()
            .expect("world-writable");
        assert!(reason.contains("every user"), "{reason}");
        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A folder every user may write, without the sticky bit /tmp has.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let reason = untrusted_library_reason(&lib)
            .unwrap()
            .expect("open folder");
        assert!(reason.contains("folder"), "{reason}");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(untrusted_library_reason(&lib).unwrap(), None);

        // Judged through a symbolic link: the file it names.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join("link_bridge.so");
        std::os::unix::fs::symlink(&lib, &link).unwrap();
        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert!(untrusted_library_reason(&link).unwrap().is_some());

        assert!(
            untrusted_library_reason(&dir).unwrap().is_some(),
            "a folder"
        );
        assert!(untrusted_library_reason(&dir.join("missing.so")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
