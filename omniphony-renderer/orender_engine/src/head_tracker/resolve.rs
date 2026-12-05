//! Where the `omniphony-tracker` helper executable is looked for.
//!
//! There is no setting for it: the helper is an executable the engine
//! starts, and the configuration file is shared by every user of the
//! machine while the control port is open to every local account, so
//! neither may choose it. The helper is found where it is installed:
//!
//! 1. `$ORENDER_TRACKER_HELPER`, when set and not empty: a developer
//!    override, the full path of the helper to run. Only the user who
//!    launches the engine (or the player embedding it) controls it. It is
//!    then the only candidate: a wrong path is reported by name, never
//!    silently replaced by another helper found elsewhere.
//! 2. Next to the current executable (`orender`, or the player embedding the
//!    engine): the "one folder" install and the build tree.
//! 3. Next to the engine library: first the directory of the module this
//!    code was actually loaded from, as the dynamic loader reports it
//!    (`dladdr` on Unix and macOS, `GetModuleHandleExW` on Windows), so a
//!    host that loads a standalone `liborender` by its absolute path (mpv's
//!    `--ad-orender-library`) finds the helper shipped beside it; then the
//!    directory of `$ORENDER_LIBRARY` (how a player is pointed at a given
//!    `liborender`), then the per-user engine directory Studio deploys
//!    `liborender` to (`<local data>/omniphony/lib`), which is where a
//!    player finds it by default. When the engine is linked into the
//!    executable (`orender`), the module is the executable: step 2 already
//!    covers it.
//! 4. Every directory of `PATH` (a packaged install's `/usr/bin`).
//!
//! The search (steps 2 to 4) passes over a file the process cannot execute
//! (on Unix, one with no execute permission bit): a stray copy without the
//! bit beside the host does not shadow a working helper further on. The
//! `$ORENDER_TRACKER_HELPER` file is taken as it is, and a file there that
//! cannot run is reported when it fails to start.
//!
//! **Service mode** ([`restrict_to_install_dir`]): a Windows service runs
//! with more privileges than the users who can reach its loopback control
//! port or edit its shared configuration, so it must not start an
//! executable they choose. Only step 2 is then tried — the service binary's
//! own directory, the installation folder —
//! and `$ORENDER_TRACKER_HELPER`, the engine module's directory,
//! `$ORENDER_LIBRARY`, the per-user engine directory and `PATH` are
//! ignored; an `$ORENDER_TRACKER_HELPER` that is
//! set is reported as ignored. Where that directory is proves nothing, so
//! before the helper found there is accepted its permissions are read
//! ([`super::protection`]): the helper file, its folder and every folder
//! above it must be owned by, and only modifiable by, the machine's
//! administrators (SYSTEM, Administrators, TrustedInstaller). An install
//! that ordinary users can add files to, replace or rename, or whose
//! permissions cannot be read, starts no helper at all, and the status
//! names the file or folder and why. The helper is then launched by the
//! canonical path that was checked. The switch is read here, at every
//! start.
//!
//! Only the Windows service sets it: no other way the product runs gives
//! the engine more privileges than the users who can reach it. The Linux
//! unit (`packaging/systemd/omniphony-renderer.service`) is a user unit, and
//! `orender`, a player or Studio otherwise runs as the user who started it,
//! whose environment already decides what that user runs.
//!
//! The search only looks in absolute directories: a bare library name in
//! `$ORENDER_LIBRARY`, one the loader searches for, or a relative `PATH`
//! entry, never makes it look in the working directory. The file found is
//! launched by its absolute path: a relative `$ORENDER_TRACKER_HELPER` names
//! the file checked, not whatever `PATH` would find under that name.
//!
//! Resolved on the supervisor's thread at each start, never on the audio
//! path, so a helper installed while the engine runs is found at the next
//! retry.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// The developer override: the full path of the helper to run.
pub const HELPER_ENV: &str = "ORENDER_TRACKER_HELPER";

/// Set once by a host that runs with more privileges than its clients.
static RESTRICTED_TO_INSTALL_DIR: AtomicBool = AtomicBool::new(false);

/// From now on, run only the helper installed next to the current
/// executable, whatever the environment says (see the module docs). Set by
/// the Windows service entry point before anything renders; never cleared.
pub fn restrict_to_install_dir() {
    RESTRICTED_TO_INSTALL_DIR.store(true, Ordering::SeqCst);
}

/// Whether [`restrict_to_install_dir`] was called.
pub fn restricted_to_install_dir() -> bool {
    RESTRICTED_TO_INSTALL_DIR.load(Ordering::SeqCst)
}

/// The helper's file name on this platform.
pub fn helper_file_name() -> String {
    format!("omniphony-tracker{}", std::env::consts::EXE_SUFFIX)
}

/// The `$ORENDER_TRACKER_HELPER` override, if set and not empty.
fn override_path(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    env(HELPER_ENV).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The places [`resolve`] tries, in order. `exe_dir`, `module_dir` (the
/// directory of the module holding the engine, see [`engine_module_dir`]),
/// `env` and `restricted` ([`restrict_to_install_dir`]) are passed in so the
/// order is testable without touching the process.
pub fn candidates(
    exe_dir: Option<PathBuf>,
    module_dir: Option<PathBuf>,
    env: &dyn Fn(&str) -> Option<OsString>,
    restricted: bool,
) -> Vec<PathBuf> {
    let name = helper_file_name();
    if restricted {
        return exe_dir.map(|dir| dir.join(&name)).into_iter().collect();
    }
    if let Some(path) = override_path(env) {
        return vec![path];
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    dirs.extend(exe_dir);
    dirs.extend(module_dir);
    if let Some(lib) = env("ORENDER_LIBRARY").filter(|v| !v.is_empty()) {
        dirs.extend(Path::new(&lib).parent().map(Path::to_path_buf));
    }
    dirs.extend(crate::bridge_loader::user_engine_dir(env));
    if let Some(path) = env("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    let mut out: Vec<PathBuf> = Vec::with_capacity(dirs.len());
    // Never the working directory, which anyone's files may be in: a library
    // named for the loader to find (`liborender.so.0`) has an empty parent,
    // and a relative path may name another folder than when it was set.
    for dir in dirs.into_iter().filter(|dir| dir.is_absolute()) {
        let candidate = dir.join(&name);
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

/// The helper [`resolve`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// Absolute path of the file found.
    pub path: PathBuf,
    /// Something the user should know although the helper was found: an
    /// `$ORENDER_TRACKER_HELPER` ignored in service mode.
    pub note: Option<String>,
}

/// The helper to run, or the message saying where it was looked for.
pub fn resolve() -> Result<Resolved, String> {
    // This crate's unit tests never run a helper this machine happens to
    // have installed: they look nowhere, so the helper is missing. The
    // integration tests point the engine at their fake helper through
    // `$ORENDER_TRACKER_HELPER`.
    if cfg!(test) {
        return resolve_in(None, None, &|_| None, false);
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let restricted = restricted_to_install_dir();
    // Service mode never looks there: skip asking the loader at all.
    let module_dir = if restricted {
        None
    } else {
        engine_module_dir()
    };
    resolve_in(
        exe_dir,
        module_dir,
        &|key| std::env::var_os(key),
        restricted,
    )
}

/// The directory of the module (shared library, or executable when the
/// engine is linked in) this code was loaded from, as the dynamic loader
/// reports it. The loader may report the path the module was opened by,
/// relative (`dlopen("./bundle/liborender.so")`, or glibc's `argv[0]` for
/// the main program): on Linux the file mapped at this code's address is
/// read from `/proc/self/maps` instead, which is absolute; elsewhere a
/// relative answer is dropped (`None`), the working directory having
/// possibly changed since the load.
pub fn engine_module_dir() -> Option<PathBuf> {
    let path = module_path()?;
    let path = if path.is_absolute() {
        path
    } else {
        mapped_module_path()?
    };
    path.parent().map(Path::to_path_buf)
}

/// The absolute path of the file mapped at this function's address, from
/// `/proc/self/maps` (`start-end perms offset dev inode path`). Read as
/// bytes: a path there may be any bytes (another mapped file's name need
/// not be UTF-8), and only the address fields are text.
#[cfg(target_os = "linux")]
fn mapped_module_path() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let addr = mapped_module_path as fn() -> Option<PathBuf> as usize;
    let maps = std::fs::read("/proc/self/maps").ok()?;
    maps.split(|&b| b == b'\n').find_map(|line| {
        let mut fields = line.splitn(6, |&b| b == b' ');
        let range = std::str::from_utf8(fields.next()?).ok()?;
        let (start, end) = range.split_once('-')?;
        let (start, end) = (
            usize::from_str_radix(start, 16).ok()?,
            usize::from_str_radix(end, 16).ok()?,
        );
        if !(start..end).contains(&addr) {
            return None;
        }
        let raw = fields.nth(4)?;
        let raw = &raw[raw.iter().position(|&b| b != b' ')?..];
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(raw));
        path.is_absolute().then_some(path)
    })
}

#[cfg(not(target_os = "linux"))]
fn mapped_module_path() -> Option<PathBuf> {
    None
}

/// The file the module containing this function was loaded from.
#[cfg(unix)]
fn module_path() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let addr = module_path as fn() -> Option<PathBuf> as *const libc::c_void;
    // SAFETY: `Dl_info` is plain data (pointers and integers): all-zero is a
    // valid value for `dladdr` to fill in.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: `addr` is the address of a function in this module and `info`
    // a valid, writable `Dl_info`.
    if unsafe { libc::dladdr(addr, &mut info) } == 0 || info.dli_fname.is_null() {
        return None;
    }
    // SAFETY: on success `dli_fname` points to a NUL-terminated string owned
    // by the loader, valid while the module stays loaded (this code runs in
    // it); it is copied before returning.
    let name = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) };
    let bytes = name.to_bytes();
    (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

/// The file the module containing this function was loaded from.
#[cfg(windows)]
fn module_path() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW,
    };
    let addr = module_path as fn() -> Option<PathBuf> as *const u16;
    let mut module: HMODULE = std::ptr::null_mut();
    // SAFETY: with FROM_ADDRESS the "name" is an address inside the module
    // (this function); UNCHANGED_REFCOUNT takes no reference, so nothing is
    // to be released, and this module stays loaded while its code runs.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            addr,
            &mut module,
        )
    };
    if found == 0 || module.is_null() {
        return None;
    }
    // Long paths can exceed MAX_PATH: grow until the name fits.
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `buf` is writable for `buf.len()` UTF-16 units.
        let len =
            unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if len == 0 {
            return None;
        }
        if len < buf.len() {
            buf.truncate(len);
            return Some(PathBuf::from(OsString::from_wide(&buf)));
        }
        if buf.len() >= 1 << 16 {
            return None;
        }
        buf.resize(buf.len() * 2, 0);
    }
}

#[cfg(not(any(unix, windows)))]
fn module_path() -> Option<PathBuf> {
    None
}

/// Keep the module (shared library) this code is in loaded until the process
/// exits, whatever its host unloads: threads outlive the last engine (the
/// supervisor, kept for the next track's engine), and unloading the library
/// would unmap the code they resume in. A no-op for a host that links the
/// engine into its executable. Returns whether the module is pinned.
///
/// Nothing calls it in this revision: the helper supervisor, which keeps
/// such a thread, calls it once before starting it (next part of the
/// series). It sits here with the other questions to the dynamic loader.
#[cfg(unix)]
pub fn pin_module() -> bool {
    let addr = pin_module as fn() -> bool as *const libc::c_void;
    // SAFETY: as in `module_path`; `dli_fname` is the loader's own name for
    // the module, so `RTLD_NOLOAD` finds the loaded one by it, even a
    // relative one after a change of directory. The handle is kept for good.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(addr, &mut info) == 0 || info.dli_fname.is_null() {
            return false;
        }
        !libc::dlopen(
            info.dli_fname,
            libc::RTLD_LAZY | libc::RTLD_NOLOAD | libc::RTLD_NODELETE,
        )
        .is_null()
    }
}

/// Keep the module this code is in loaded (see the Unix version).
#[cfg(windows)]
pub fn pin_module() -> bool {
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
    };
    let addr = pin_module as fn() -> bool as *const u16;
    let mut module: HMODULE = std::ptr::null_mut();
    // SAFETY: with FROM_ADDRESS the "name" is an address inside the module.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            addr,
            &mut module,
        ) != 0
    }
}

#[cfg(not(any(unix, windows)))]
pub fn pin_module() -> bool {
    false
}

/// [`resolve`] with the process's state passed in (see [`candidates`]).
pub fn resolve_in(
    exe_dir: Option<PathBuf>,
    module_dir: Option<PathBuf>,
    env: &dyn Fn(&str) -> Option<OsString>,
    restricted: bool,
) -> Result<Resolved, String> {
    resolve_checked(
        exe_dir,
        module_dir,
        env,
        restricted,
        &super::protection::check_install,
    )
}

/// [`resolve_in`] with the service-mode check passed in: `protected` takes
/// the helper found and returns the path to launch (the canonical one it
/// checked), or why the service may not trust it.
pub fn resolve_checked(
    exe_dir: Option<PathBuf>,
    module_dir: Option<PathBuf>,
    env: &dyn Fn(&str) -> Option<OsString>,
    restricted: bool,
    protected: &dyn Fn(&Path) -> Result<PathBuf, String>,
) -> Result<Resolved, String> {
    let candidates = candidates(exe_dir, module_dir, env, restricted);
    let overridden = override_path(env);
    let ignored = restricted.then_some(overridden.as_deref()).flatten();
    // Only a search with somewhere else to look skips what cannot run: the
    // override, or the one place service mode allows, is the helper, and
    // its failure to start says why.
    let searching = !restricted && overridden.is_none();
    match first_file(&candidates, searching) {
        Some(path) if restricted => match protected(&path) {
            Ok(path) => Ok(Resolved {
                path,
                note: ignored.map(ignored_message),
            }),
            Err(reason) => Err(unprotected_message(&reason, ignored)),
        },
        Some(path) => Ok(Resolved {
            // The exact file checked: `Command` would search `PATH` for a
            // bare relative name instead of taking the one found here.
            path: std::path::absolute(&path).unwrap_or(path),
            note: ignored.map(ignored_message),
        }),
        None => Err(not_found_message(
            overridden.as_deref(),
            &candidates,
            restricted,
        )),
    }
}

fn first_file(candidates: &[PathBuf], executable_only: bool) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|path| path.is_file() && (!executable_only || may_execute(path)))
        .cloned()
}

/// Whether this process may execute the file at `path`: on Unix, the
/// kernel's answer for the effective user and group (`faccessat` with
/// `AT_EACCESS`), so a file whose execute bit is someone else's is skipped
/// like one with none; elsewhere every file is a candidate (`.exe` by its
/// name).
fn may_execute(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated string for the call.
        unsafe {
            libc::faccessat(
                libc::AT_FDCWD,
                c_path.as_ptr(),
                libc::X_OK,
                libc::AT_EACCESS,
            ) == 0
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

fn unprotected_message(reason: &str, ignored: Option<&Path>) -> String {
    let mut message = format!(
        "head tracking hardware is not available to this service: a service only \
         starts a tracker helper that only administrators can modify, and {reason}"
    );
    if let Some(path) = ignored {
        message.push_str("; ");
        message.push_str(&ignored_message(path));
    }
    message
}

fn ignored_message(path: &Path) -> String {
    format!(
        "{HELPER_ENV}='{}' is ignored in service mode; only the installed helper runs",
        path.display()
    )
}

fn not_found_message(
    overridden: Option<&Path>,
    candidates: &[PathBuf],
    restricted: bool,
) -> String {
    if restricted {
        let looked = candidates
            .first()
            .map_or_else(|| "nowhere".to_string(), |p| p.display().to_string());
        let mut message = format!(
            "{} not found next to the service executable (looked in: {looked}); \
             reinstall it there",
            helper_file_name()
        );
        if let Some(path) = overridden {
            message.push_str("; ");
            message.push_str(&ignored_message(path));
        }
        return message;
    }
    match overridden {
        Some(path) => format!(
            "the tracker helper '{}' ({HELPER_ENV}) is not a file",
            path.display()
        ),
        None => {
            // The search can be long (PATH); name the first few places.
            const SHOWN: usize = 4;
            let mut shown: Vec<String> = candidates
                .iter()
                .take(SHOWN)
                .map(|p| p.display().to_string())
                .collect();
            if candidates.len() > SHOWN {
                shown.push("PATH".into());
            }
            format!(
                "{} not found (looked in: {}); install it next to the player or the engine",
                helper_file_name(),
                shown.join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, OsString)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let pairs: Vec<(String, OsString)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn the_override_is_the_only_candidate() {
        let env = env_of(&[
            ("PATH", OsString::from("/usr/bin")),
            (HELPER_ENV, OsString::from("/opt/x/tracker")),
        ]);
        let found = candidates(Some("/exe".into()), None, &env, false);
        assert_eq!(found, vec![PathBuf::from("/opt/x/tracker")]);
        // Empty means search.
        let env = env_of(&[
            ("PATH", std::env::temp_dir().into_os_string()),
            (HELPER_ENV, OsString::new()),
        ]);
        assert!(candidates(Some(std::env::temp_dir().join("exe")), None, &env, false).len() > 1);
    }

    #[test]
    fn the_search_order_is_exe_module_library_engine_dir_then_path() {
        let root = std::env::temp_dir().join("orender-tracker-resolve-order");
        let lib_dir = root.join("lib");
        let path_dirs = std::env::join_paths([root.join("bin1"), root.join("bin2")]).unwrap();
        let mut pairs = vec![
            (
                "ORENDER_LIBRARY",
                lib_dir.join("liborender.so").into_os_string(),
            ),
            ("PATH", path_dirs),
        ];
        // The per-user engine directory rests on these.
        for key in ["LOCALAPPDATA", "HOME", "XDG_DATA_HOME"] {
            pairs.push((key, root.join("data").into_os_string()));
        }
        let env = env_of(&pairs);
        let found = candidates(
            Some(root.join("exe")),
            Some(root.join("module")),
            &env,
            false,
        );
        let name = helper_file_name();
        let engine_dir = crate::bridge_loader::user_engine_dir(&env).unwrap();
        assert_eq!(
            found,
            vec![
                root.join("exe").join(&name),
                root.join("module").join(&name),
                lib_dir.join(&name),
                engine_dir.join(&name),
                root.join("bin1").join(&name),
                root.join("bin2").join(&name),
            ]
        );
    }

    /// A bare or relative library name, or a relative directory, adds no
    /// candidate: none is relative to the working directory.
    #[test]
    fn the_search_never_looks_in_the_working_directory() {
        let path = std::env::temp_dir().join("bin");
        let dirs = [PathBuf::new(), ".".into(), "rel".into(), path.clone()];
        let path_var = std::env::join_paths(dirs).unwrap();
        for library in ["liborender.so.0", "./liborender.so", "lib/liborender.so"] {
            let mut pairs = vec![
                ("ORENDER_LIBRARY", OsString::from(library)),
                ("PATH", path_var.clone()),
            ];
            for key in ["LOCALAPPDATA", "HOME", "XDG_DATA_HOME"] {
                pairs.push((key, OsString::from("data")));
            }
            let env = env_of(&pairs);
            assert_eq!(
                candidates(None, Some("module".into()), &env, false),
                vec![path.join(helper_file_name())],
                "{library}"
            );
        }
    }

    /// Service mode: whatever the environment names, only the helper next to
    /// the service executable is a candidate.
    #[test]
    fn service_mode_only_looks_next_to_the_executable() {
        let root = std::env::temp_dir().join("orender-tracker-resolve-service");
        let mut pairs = vec![
            (
                "ORENDER_LIBRARY",
                root.join("lib").join("liborender.so").into_os_string(),
            ),
            ("PATH", root.join("bin").into_os_string()),
        ];
        for key in ["LOCALAPPDATA", "HOME", "XDG_DATA_HOME"] {
            pairs.push((key, root.join("data").into_os_string()));
        }
        let exe = root.join("install");
        let only = vec![exe.join(helper_file_name())];
        let module = Some(root.join("module"));
        assert_eq!(
            candidates(Some(exe.clone()), module.clone(), &env_of(&pairs), true),
            only,
            "the engine module's directory is ignored"
        );
        pairs.push((HELPER_ENV, OsString::from("/home/user/evil")));
        let env = env_of(&pairs);
        assert_eq!(
            candidates(Some(exe.clone()), None, &env, true),
            only,
            "the override is ignored"
        );
        assert!(candidates(None, None, &env, true).is_empty());
    }

    /// The installed helper is trusted only once the service-mode check
    /// accepts it, and launched by the path that check returns; a refusal
    /// is the status, naming why. Outside service mode nothing is checked.
    #[test]
    fn service_mode_launches_only_a_helper_the_check_accepts() {
        let scratch = super::super::ScratchDir::new("orender-tracker-resolve-service-checked");
        let dir = scratch.path().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let installed = dir.join(helper_file_name());
        std::fs::write(&installed, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = env_of(&[]);
        let checked = std::cell::RefCell::new(Vec::new());
        let refuse = |path: &Path| {
            checked.borrow_mut().push(path.to_path_buf());
            Err(format!(
                "'{}' lets Users (S-1-5-32-545) add files",
                path.display()
            ))
        };
        let refused = resolve_checked(Some(dir.clone()), None, &env, true, &refuse).unwrap_err();
        assert!(
            refused.contains("only administrators can modify")
                && refused.contains("Users (S-1-5-32-545) add files"),
            "{refused}"
        );
        assert_eq!(*checked.borrow(), vec![installed.clone()]);

        // Accepted: the path the check returns is the one launched.
        let launched = PathBuf::from("/checked/canonical/omniphony-tracker");
        let accept = |_: &Path| Ok(launched.clone());
        let found = resolve_checked(Some(dir.clone()), None, &env, true, &accept).unwrap();
        assert_eq!(found.path, launched);

        // Outside service mode the check is never consulted.
        checked.borrow_mut().clear();
        let found = resolve_checked(Some(dir.clone()), None, &env, false, &refuse).unwrap();
        assert_eq!(found.path, installed);
        assert!(checked.borrow().is_empty());

        // No helper installed: not found, and nothing to check.
        std::fs::remove_dir_all(&dir).unwrap();
        let missing = resolve_checked(Some(dir), None, &env, true, &refuse).unwrap_err();
        assert!(missing.contains("not found"), "{missing}");
        assert!(checked.borrow().is_empty());
        assert!(resolve_checked(None, None, &env, true, &refuse).is_err());
    }

    /// The ignored override is said, found or not, accepted or refused.
    #[test]
    fn service_mode_reports_an_ignored_override() {
        let scratch = super::super::ScratchDir::new("orender-tracker-resolve-service-found");
        let dir = scratch.path().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let installed = dir.join(helper_file_name());
        std::fs::write(&installed, b"").unwrap();
        let env = env_of(&[(HELPER_ENV, OsString::from("/elsewhere/tracker"))]);
        let accept = |path: &Path| Ok(path.to_path_buf());
        let found = resolve_checked(Some(dir.clone()), None, &env, true, &accept).unwrap();
        assert_eq!(found.path, installed);
        assert!(
            found
                .note
                .as_deref()
                .is_some_and(|n| n.contains("/elsewhere/tracker") && n.contains("service mode")),
            "{found:?}"
        );
        assert_eq!(
            resolve_checked(Some(dir.clone()), None, &env_of(&[]), true, &accept)
                .unwrap()
                .note,
            None
        );
        let refuse = |_: &Path| Err("'x' is owned by S-1-5-21-1".to_string());
        let refused = resolve_checked(Some(dir.clone()), None, &env, true, &refuse).unwrap_err();
        assert!(
            refused.contains("owned by") && refused.contains("/elsewhere/tracker"),
            "{refused}"
        );
        // The platform check: off Windows it accepts the canonical path; on
        // Windows it reads the build folder's permissions, which only an
        // elevated run creates administrator-owned.
        let platform = resolve_in(Some(dir.clone()), None, &env_of(&[]), true);
        #[cfg(not(windows))]
        assert_eq!(platform.unwrap().path, installed.canonicalize().unwrap());
        #[cfg(windows)]
        match platform {
            Ok(found) => assert_eq!(found.path, installed.canonicalize().unwrap()),
            Err(refused) => assert!(
                refused.contains("only administrators can modify"),
                "{refused}"
            ),
        }
        std::fs::remove_dir_all(&dir).unwrap();

        let missing = resolve_checked(Some(dir), None, &env, true, &accept).unwrap_err();
        assert!(
            missing.contains("service") && missing.contains("/elsewhere/tracker"),
            "{missing}"
        );
    }

    /// A relative override names the file in the working directory,
    /// launched by its absolute path rather than searched for in `PATH`.
    #[test]
    fn the_file_found_is_returned_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let scratch = super::super::ScratchDir::new("orender-tracker-resolve-relative");
        let dir = scratch.path().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(helper_file_name());
        std::fs::write(&file, b"").unwrap();
        // Relative to the working directory, without touching it.
        let relative = pathdiff(&file, &cwd);
        let env = env_of(&[(HELPER_ENV, relative.into_os_string())]);
        let found = resolve_in(None, None, &env, false).unwrap();
        assert!(found.path.is_absolute(), "{found:?}");
        assert_eq!(
            found.path.canonicalize().unwrap(),
            file.canonicalize().unwrap()
        );
    }

    /// `path` relative to `base` (both absolute, `path` inside a sibling or
    /// descendant tree): enough `..` to reach their common ancestor.
    fn pathdiff(path: &Path, base: &Path) -> PathBuf {
        let path: Vec<_> = path.components().collect();
        let base: Vec<_> = base.components().collect();
        let common = path.iter().zip(&base).take_while(|(a, b)| a == b).count();
        let mut out = PathBuf::new();
        for _ in common..base.len() {
            out.push("..");
        }
        for part in &path[common..] {
            out.push(part.as_os_str());
        }
        out
    }

    /// A file without the execute bit found first does not shadow a helper
    /// further on in the search; named by the override, it is still the one.
    #[cfg(unix)]
    #[test]
    fn the_search_skips_files_that_cannot_run() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = super::super::ScratchDir::new("orender-tracker-resolve-not-executable");
        let root = scratch.path().to_path_buf();
        let (exe_dir, bin) = (root.join("exe"), root.join("bin"));
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let stray = exe_dir.join(helper_file_name());
        std::fs::write(&stray, b"").unwrap();
        std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o644)).unwrap();
        let working = bin.join(helper_file_name());
        std::fs::write(&working, b"").unwrap();
        std::fs::set_permissions(&working, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = env_of(&[("PATH", bin.clone().into_os_string())]);

        let found = resolve_in(Some(exe_dir.clone()), None, &env, false).unwrap();
        assert_eq!(found.path, working);
        // An execute bit for others only does not let its owner run it
        // (root may run anything with an execute bit: not checked there).
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o641)).unwrap();
            let found = resolve_in(Some(exe_dir.clone()), None, &env, false).unwrap();
            assert_eq!(found.path, working);
        }
        // Nothing runnable anywhere: not found.
        std::fs::set_permissions(&working, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(resolve_in(Some(exe_dir.clone()), None, &env, false).is_err());
        // Named by the override, it is taken (and fails at its start,
        // reported).
        let env = env_of(&[
            ("PATH", bin.clone().into_os_string()),
            (HELPER_ENV, stray.clone().into_os_string()),
        ]);
        let explicit = resolve_in(Some(exe_dir), None, &env, false).unwrap();
        assert_eq!(explicit.path, stray);
    }

    #[test]
    fn duplicates_keep_their_first_place() {
        let dir = std::env::temp_dir().join("same");
        let env = env_of(&[("PATH", dir.clone().into_os_string())]);
        // The engine linked into the executable: its module is the executable.
        let found = candidates(Some(dir.clone()), Some(dir.clone()), &env, false);
        assert_eq!(found, vec![dir.join(helper_file_name())]);
    }

    /// The engine library loaded by absolute path from its own folder (a
    /// standalone `liborender` archive): the helper beside it is found
    /// without `$ORENDER_LIBRARY`.
    #[test]
    fn the_helper_beside_the_loaded_engine_module_is_found() {
        let scratch = super::super::ScratchDir::new("orender-tracker-resolve-module");
        let root = scratch.path().to_path_buf();
        let (exe_dir, module_dir) = (root.join("player"), root.join("archive"));
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&module_dir).unwrap();
        let helper = module_dir.join(helper_file_name());
        std::fs::write(&helper, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = env_of(&[]);
        let found = resolve_in(Some(exe_dir.clone()), Some(module_dir), &env, false).unwrap();
        assert_eq!(found.path, helper);
        assert!(resolve_in(Some(exe_dir), None, &env, false).is_err());
    }

    /// The file mapped at this code's address, the fallback for a module
    /// the loader names by a relative path, is the test executable,
    /// absolute.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_mapped_module_is_this_executable() {
        // Another mapped file whose name is not UTF-8 does not get in the
        // way of the lookup.
        use std::os::unix::ffi::OsStrExt;
        let scratch = super::super::ScratchDir::new("orender-tracker-maps");
        let odd = scratch
            .path()
            .join(std::ffi::OsStr::from_bytes(b"orender-tracker-maps-\xff"));
        std::fs::write(&odd, [0u8; 4096]).unwrap();
        let file = std::fs::File::open(&odd).unwrap();
        // SAFETY: a private read-only mapping of a file this test owns,
        // unmapped below.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                std::os::fd::AsRawFd::as_raw_fd(&file),
                0,
            )
        };
        assert_ne!(map, libc::MAP_FAILED);
        let mapped = mapped_module_path().expect("this code is mapped from a file");
        // SAFETY: the mapping made above, 4096 bytes.
        unsafe { libc::munmap(map, 4096) };
        drop(file);
        assert!(mapped.is_absolute(), "{}", mapped.display());
        assert_eq!(
            mapped.canonicalize().unwrap(),
            std::env::current_exe().unwrap().canonicalize().unwrap()
        );
    }

    /// The loader names the module holding this code (here the test
    /// executable) by an absolute path to an existing folder, or not at all.
    #[test]
    fn the_engine_module_dir_is_an_absolute_folder() {
        if let Some(dir) = engine_module_dir() {
            assert!(dir.is_absolute() && dir.is_dir(), "{}", dir.display());
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            let exe = std::env::current_exe().unwrap();
            let module = module_path().expect("the loader knows this module");
            assert_eq!(
                module.file_name(),
                exe.file_name(),
                "{} vs {}",
                module.display(),
                exe.display()
            );
        }
    }

    #[test]
    fn a_missing_helper_names_where_it_was_looked_for() {
        let explicit = not_found_message(Some(Path::new("/nope/tracker")), &[], false);
        assert!(
            explicit.contains("/nope/tracker") && explicit.contains(HELPER_ENV),
            "{explicit}"
        );
        let searched = not_found_message(None, &[PathBuf::from("/a/omniphony-tracker")], false);
        assert!(searched.contains("/a/omniphony-tracker"), "{searched}");
        let env = env_of(&[(
            HELPER_ENV,
            OsString::from("/definitely/not/here/omniphony-tracker"),
        )]);
        let missing = resolve_in(Some("/exe".into()), None, &env, false).unwrap_err();
        assert!(
            missing.contains("/definitely/not/here/omniphony-tracker"),
            "{missing}"
        );
    }
}
