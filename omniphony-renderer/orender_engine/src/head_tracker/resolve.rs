//! Where the `omniphony-tracker` helper executable is looked for.
//!
//! There is no setting for it: the helper is an executable the engine
//! starts, the control port is open to every local account, and the
//! configuration file may be shared too (machine-wide by default on
//! Windows; a per-user file by default on Unix), so neither may choose it.
//! The helper is found where it is installed:
//!
//! 1. `$ORENDER_TRACKER_HELPER`, when set and not empty: a developer
//!    override, the full path of the helper to run. Only the user who
//!    launches the engine (or the player embedding it) controls it. It is
//!    then the only candidate: a wrong path is reported by name, never
//!    silently replaced by another helper found elsewhere.
//! 2. Next to the current executable (`orender`, or the player embedding the
//!    engine): the "one folder" install and the build tree.
//! 3. Next to the engine library: first the directory of the module this
//!    code was actually loaded from (on Linux the file the kernel maps it
//!    from, `/proc/self/maps`; elsewhere the dynamic loader's answer,
//!    `dladdr` on macOS and other Unix, `GetModuleHandleExW` on Windows), so a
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
//! This search is for a host that runs as the user who started it (a
//! player, Studio, `orender` from a shell), whose environment already
//! decides what that user runs. Standalone `orender` can also run as a
//! Windows service (`run_as_service`, registered as
//! `NT SERVICE\omniphony-renderer` by Studio's Install service action or the
//! installer's `/ALLUSERS /SERVICE`), an account other than those that reach
//! its control port: there, whatever the account, `run_as_service` calls
//! [`super::refuse_helper_launches`] and the supervisor starts no helper at
//! all, so this search never runs in the service.
//!
//! The search only looks in absolute directories: a bare library name in
//! `$ORENDER_LIBRARY`, one the loader searches for, or a relative `PATH`
//! entry, never makes it look in the working directory. The file found is
//! launched by its absolute path: a relative `$ORENDER_TRACKER_HELPER` names
//! the file checked, not whatever `PATH` would find under that name.
//!
//! The supervisor calls [`resolve`] on its own thread at each start, never on
//! the audio path, so a helper installed while the engine runs is found at
//! the next retry.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The developer override: the full path of the helper to run.
pub const HELPER_ENV: &str = "ORENDER_TRACKER_HELPER";

/// The helper's file name on this platform.
pub fn helper_file_name() -> String {
    format!("omniphony-tracker{}", std::env::consts::EXE_SUFFIX)
}

/// The `$ORENDER_TRACKER_HELPER` override, if set and not empty.
fn override_path(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    env(HELPER_ENV).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The places [`resolve`] tries, in order. `exe_dir`, `module_dir` (the
/// directory of the module holding the engine, see [`engine_module_dir`])
/// and `env` are passed in so the order is testable without touching the
/// process.
pub fn candidates(
    exe_dir: Option<PathBuf>,
    module_dir: Option<PathBuf>,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let name = helper_file_name();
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

/// The absolute path of the helper to run, or the message saying where it
/// was looked for.
pub fn resolve() -> Result<PathBuf, String> {
    // This crate's unit tests never run a helper this machine happens to
    // have installed: they look nowhere, so the helper is missing. A test
    // that needs a helper names its fake one through `resolve_in`.
    if cfg!(test) {
        return resolve_in(None, None, &|_| None);
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    resolve_in(exe_dir, engine_module_dir(), &|key| std::env::var_os(key))
}

/// The directory of the module (shared library, or executable when the
/// engine is linked in) this code was loaded from, as the dynamic loader
/// reports it. The loader reports the path the module was opened by, which
/// may be relative (`dlopen("./bundle/liborender.so")`) or, for the main
/// program under glibc, whatever `argv[0]` its launcher passed: on Linux the
/// file mapped at this code's address is read from `/proc/self/maps` first,
/// which the kernel names absolute; the loader's answer is the fallback, and
/// a relative one is dropped (`None`), the working directory having possibly
/// changed since the load.
pub fn engine_module_dir() -> Option<PathBuf> {
    let path = mapped_module_path().or_else(|| module_path().filter(|p| p.is_absolute()))?;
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
        // A file replaced since it was mapped (an upgrade, a rebuild) is
        // named with this suffix; its folder is still where it was loaded
        // from.
        let raw = raw.strip_suffix(b" (deleted)").unwrap_or(raw);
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
/// would unmap the code they resume in. Returns whether the module stays
/// loaded: always for a host that links the engine into its executable,
/// whose main program is never unloaded.
///
/// The helper supervisor calls it when it starts such a thread, so an
/// engine that never runs a helper pins nothing. It sits here with the
/// other questions to the dynamic loader.
#[cfg(unix)]
pub fn pin_module() -> bool {
    let addr = pin_module as fn() -> bool as *const libc::c_void;
    // SAFETY: as in `module_path`; `dli_fname` is the loader's own name for
    // the module, so `RTLD_NOLOAD` finds the loaded one by it, even a
    // relative one after a change of directory. The handle is kept for good.
    // The engine linked into the executable (standalone `orender`): the main
    // program stays mapped for the life of the process, and the loader does
    // not open it again by the name it reports for it. Asked before `dladdr`,
    // which knows nothing of a static executable.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if main_program_contains(addr) {
        return true;
    }
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(addr, &mut info) == 0 || info.dli_fname.is_null() {
            return false;
        }
        #[cfg(target_os = "macos")]
        if is_main_image(&info) {
            return true;
        }
        !libc::dlopen(
            info.dli_fname,
            libc::RTLD_LAZY | libc::RTLD_NOLOAD | libc::RTLD_NODELETE,
        )
        .is_null()
    }
}

/// Whether `addr` lies in the main program rather than in a shared library:
/// checked against the loadable segments of the first object
/// `dl_iterate_phdr` reports, which glibc and musl make the main program.
/// Where another object comes first, the answer is `false` and the loader
/// decides as for a shared library.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn main_program_contains(addr: *const libc::c_void) -> bool {
    unsafe extern "C" fn first(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        data: *mut libc::c_void,
    ) -> libc::c_int {
        // SAFETY: the loader passes a valid `dl_phdr_info` for the call, and
        // `data` is the `(usize, bool)` handed to `dl_iterate_phdr` below.
        let (info, found) = unsafe { (&*info, &mut *data.cast::<(usize, bool)>()) };
        let bias = info.dlpi_addr as usize;
        for i in 0..usize::from(info.dlpi_phnum) {
            // SAFETY: `dlpi_phdr` points to `dlpi_phnum` program headers.
            let header = unsafe { &*info.dlpi_phdr.add(i) };
            if header.p_type == libc::PT_LOAD {
                let start = bias.wrapping_add(header.p_vaddr as usize);
                let end = start.wrapping_add(header.p_memsz as usize);
                found.1 |= (start..end).contains(&found.0);
            }
        }
        // Only the first object is looked at (see above).
        1
    }
    let mut found = (addr as usize, false);
    // SAFETY: `first` matches the callback type and only reads what the
    // loader passes; `found` outlives the call.
    unsafe {
        libc::dl_iterate_phdr(Some(first), (&raw mut found).cast());
    }
    found.1
}

/// Whether the module `info` describes is the main program: the image dyld
/// lists first.
#[cfg(target_os = "macos")]
fn is_main_image(info: &libc::Dl_info) -> bool {
    // SAFETY: image 0 is the main executable, loaded for the whole process.
    // (libc points to the `mach2` crate for this; one call does not need it.)
    #[allow(deprecated)]
    let main = unsafe { libc::_dyld_get_image_header(0) };
    !main.is_null() && std::ptr::eq(main.cast::<libc::c_void>(), info.dli_fbase.cast_const())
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
) -> Result<PathBuf, String> {
    if let Some(path) = override_path(env) {
        // Made absolute once, and that very path is checked and returned:
        // `Command` would search `PATH` for a bare relative name, and a
        // working directory changed after the check would name another
        // file. The override is the helper: one that cannot run is reported
        // when it fails to start.
        let absolute = std::path::absolute(&path).map_err(|err| {
            format!(
                "the tracker helper '{}' ({HELPER_ENV}) has no absolute path: {err}",
                path.display()
            )
        })?;
        return if absolute.is_file() {
            Ok(absolute)
        } else {
            Err(not_found_message(Some(&path), &[]))
        };
    }
    // Every searched candidate is absolute (see `candidates`); one that
    // cannot run is skipped, since there is somewhere else to look.
    let candidates = candidates(exe_dir, module_dir, env);
    candidates
        .iter()
        .find(|path| path.is_file() && may_execute(path))
        .cloned()
        .ok_or_else(|| not_found_message(None, &candidates))
}

/// Whether this process may execute the file at `path`: on Unix, the
/// kernel's answer for the effective user and group (`faccessat` with
/// `AT_EACCESS`), so a file whose execute bit is someone else's is skipped
/// like one with none; elsewhere every file is a candidate (`.exe` by its
/// name).
///
/// Android's libc has no `AT_EACCESS` and rejects any flag with `EINVAL`.
/// There the check runs with no flag, on the real ids: Android runs no
/// setuid programs, so they are the effective ones.
fn may_execute(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        #[cfg(not(target_os = "android"))]
        const FLAGS: libc::c_int = libc::AT_EACCESS;
        #[cfg(target_os = "android")]
        const FLAGS: libc::c_int = 0;
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated string for the call.
        unsafe { libc::faccessat(libc::AT_FDCWD, c_path.as_ptr(), libc::X_OK, FLAGS) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

fn not_found_message(overridden: Option<&Path>, candidates: &[PathBuf]) -> String {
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
        let found = candidates(Some("/exe".into()), None, &env);
        assert_eq!(found, vec![PathBuf::from("/opt/x/tracker")]);
        // Empty means search.
        let env = env_of(&[
            ("PATH", std::env::temp_dir().into_os_string()),
            (HELPER_ENV, OsString::new()),
        ]);
        assert!(candidates(Some(std::env::temp_dir().join("exe")), None, &env).len() > 1);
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
        let found = candidates(Some(root.join("exe")), Some(root.join("module")), &env);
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
                candidates(None, Some("module".into()), &env),
                vec![path.join(helper_file_name())],
                "{library}"
            );
        }
    }

    /// A relative override names the file in the working directory,
    /// launched by its absolute path rather than searched for in `PATH`.
    #[test]
    fn the_file_found_is_returned_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let scratch = super::super::ScratchDir::new("orender-tracker-resolve-relative");
        let dir = scratch.path().to_path_buf();
        let file = dir.join(helper_file_name());
        std::fs::write(&file, b"").unwrap();
        // No relative path joins two Windows drives: nothing to check then.
        if file.components().next() != cwd.components().next() {
            return;
        }
        // Relative to the working directory, without touching it.
        let relative = pathdiff(&file, &cwd);
        let env = env_of(&[(HELPER_ENV, relative.into_os_string())]);
        let found = resolve_in(None, None, &env).unwrap();
        assert!(found.is_absolute(), "{found:?}");
        assert_eq!(found.canonicalize().unwrap(), file.canonicalize().unwrap());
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

        let found = resolve_in(Some(exe_dir.clone()), None, &env).unwrap();
        assert_eq!(found, working);
        // An execute bit for others only does not let its owner run it
        // (root may run anything with an execute bit: not checked there).
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o641)).unwrap();
            let found = resolve_in(Some(exe_dir.clone()), None, &env).unwrap();
            assert_eq!(found, working);
        }
        // Nothing runnable anywhere: not found.
        std::fs::set_permissions(&working, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(resolve_in(Some(exe_dir.clone()), None, &env).is_err());
        // Named by the override, it is taken (and fails at its start,
        // reported).
        let env = env_of(&[
            ("PATH", bin.clone().into_os_string()),
            (HELPER_ENV, stray.clone().into_os_string()),
        ]);
        let explicit = resolve_in(Some(exe_dir), None, &env).unwrap();
        assert_eq!(explicit, stray);
    }

    #[test]
    fn duplicates_keep_their_first_place() {
        let dir = std::env::temp_dir().join("same");
        let env = env_of(&[("PATH", dir.clone().into_os_string())]);
        // The engine linked into the executable: its module is the executable.
        let found = candidates(Some(dir.clone()), Some(dir.clone()), &env);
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
        let found = resolve_in(Some(exe_dir.clone()), Some(module_dir), &env).unwrap();
        assert_eq!(found, helper);
        assert!(resolve_in(Some(exe_dir), None, &env).is_err());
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
        // Both are the kernel's names for this executable; compared without
        // reading the file, which a rebuild may have replaced meanwhile.
        assert_eq!(mapped, running_exe());
    }

    /// The kernel's absolute name for this test executable, without the
    /// suffix it adds once the file was replaced.
    #[cfg(target_os = "linux")]
    fn running_exe() -> PathBuf {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let exe = std::fs::read_link("/proc/self/exe")
            .unwrap()
            .into_os_string()
            .into_vec();
        let exe = exe.strip_suffix(b" (deleted)").unwrap_or(&exe);
        PathBuf::from(std::ffi::OsStr::from_bytes(exe))
    }

    /// The loader names the module holding this code (here the test
    /// executable) by an absolute path to an existing folder, or not at all.
    #[test]
    fn the_engine_module_dir_is_an_absolute_folder() {
        if let Some(dir) = engine_module_dir() {
            assert!(dir.is_absolute() && dir.is_dir(), "{}", dir.display());
        }
        // The loader knows this module (its name for it depends on how the
        // test binary was launched, so only its presence is checked).
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        assert!(module_path().is_some());
        // On Linux the folder is the one the kernel maps this executable
        // from, whatever `argv[0]` says.
        #[cfg(target_os = "linux")]
        assert_eq!(engine_module_dir().as_deref(), running_exe().parent());
    }

    /// The engine linked into this test executable, as into standalone
    /// `orender`: the main program counts as pinned.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn the_module_is_pinned_when_linked_into_the_executable() {
        assert!(pin_module());
    }

    #[test]
    fn a_missing_helper_names_where_it_was_looked_for() {
        let explicit = not_found_message(Some(Path::new("/nope/tracker")), &[]);
        assert!(
            explicit.contains("/nope/tracker") && explicit.contains(HELPER_ENV),
            "{explicit}"
        );
        let searched = not_found_message(None, &[PathBuf::from("/a/omniphony-tracker")]);
        assert!(searched.contains("/a/omniphony-tracker"), "{searched}");
        let env = env_of(&[(
            HELPER_ENV,
            OsString::from("/definitely/not/here/omniphony-tracker"),
        )]);
        let missing = resolve_in(Some("/exe".into()), None, &env).unwrap_err();
        assert!(
            missing.contains("/definitely/not/here/omniphony-tracker"),
            "{missing}"
        );
    }
}
