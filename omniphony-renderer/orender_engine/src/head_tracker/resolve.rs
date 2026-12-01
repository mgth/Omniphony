//! Where the `omniphony-tracker` helper executable is looked for.
//!
//! 1. `render.binaural.head_tracking.helper_path`, when set. It is then the
//!    only candidate: a wrong explicit path is reported, never silently
//!    replaced by another helper found elsewhere.
//! 2. Next to the current executable (`orender`, or the player embedding the
//!    engine): the "one folder" install and the build tree.
//! 3. Next to the engine library, as far as that is known without asking
//!    the dynamic loader: the directory of `$ORENDER_LIBRARY` (how a player
//!    is pointed at a given `liborender`), then the per-user engine directory
//!    Studio deploys `liborender` to (`<local data>/omniphony/lib`), which is
//!    where a player finds it by default.
//! 4. Every directory of `PATH` (a packaged install's `/usr/bin`).
//!
//! The search (steps 2 to 4) passes over a file the process cannot execute
//! (on Unix, one with no execute permission bit): a stray copy without the
//! bit beside the host does not shadow a working helper further on. An
//! explicit `helper_path` is taken as it is, and a file there that cannot
//! run is reported when it fails to start.
//!
//! **Service mode** ([`restrict_to_install_dir`]): a Windows service runs
//! with more privileges than the users who can reach its loopback control
//! port or edit its shared configuration, so it must not start an
//! executable they choose. Only step 2 is then tried — the service binary's
//! own directory, under the administrator-protected installation folder —
//! and `helper_path`, `$ORENDER_LIBRARY`, the per-user engine directory and
//! `PATH` are ignored; a `helper_path` that is set is reported as ignored.
//! The switch is read here, at every start, so it covers the live options
//! and the saved configuration alike.
//!
//! The file found is launched by its absolute path: a relative candidate
//! (a relative `helper_path`, a relative `PATH` entry) names the file this
//! search checked, not whatever `PATH` would find under that name.
//!
//! Resolved on the supervisor's thread at each start, never on the audio
//! path, so a helper installed while the engine runs is found at the next
//! retry.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Set once by a host that runs with more privileges than its clients.
static RESTRICTED_TO_INSTALL_DIR: AtomicBool = AtomicBool::new(false);

/// From now on, run only the helper installed next to the current
/// executable, whatever the options say (see the module docs). Set by the
/// Windows service entry point before anything renders; never cleared.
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

/// The explicit path the options name, if any (blank means search).
fn explicit_path(explicit: Option<&str>) -> Option<&str> {
    explicit.map(str::trim).filter(|p| !p.is_empty())
}

/// The places [`resolve`] tries, in order. `exe_dir`, `env` and
/// `restricted` ([`restrict_to_install_dir`]) are passed in so the order is
/// testable without touching the process.
pub fn candidates(
    explicit: Option<&str>,
    exe_dir: Option<PathBuf>,
    env: &dyn Fn(&str) -> Option<OsString>,
    restricted: bool,
) -> Vec<PathBuf> {
    let name = helper_file_name();
    if restricted {
        return exe_dir.map(|dir| dir.join(&name)).into_iter().collect();
    }
    if let Some(path) = explicit_path(explicit) {
        return vec![PathBuf::from(path)];
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    dirs.extend(exe_dir);
    if let Some(lib) = env("ORENDER_LIBRARY").filter(|v| !v.is_empty()) {
        dirs.extend(Path::new(&lib).parent().map(Path::to_path_buf));
    }
    dirs.extend(crate::bridge_loader::user_engine_dir(env));
    if let Some(path) = env("PATH") {
        dirs.extend(std::env::split_paths(&path).filter(|d| !d.as_os_str().is_empty()));
    }
    let mut out: Vec<PathBuf> = Vec::with_capacity(dirs.len());
    for dir in dirs {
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
    /// Something the user should know although the helper was found: a
    /// `helper_path` ignored in service mode.
    pub note: Option<String>,
}

/// The helper to run, or the message saying where it was looked for.
pub fn resolve(explicit: Option<&str>) -> Result<Resolved, String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    resolve_in(
        explicit,
        exe_dir,
        &|key| std::env::var_os(key),
        restricted_to_install_dir(),
    )
}

/// [`resolve`] with the process's state passed in (see [`candidates`]).
pub fn resolve_in(
    explicit: Option<&str>,
    exe_dir: Option<PathBuf>,
    env: &dyn Fn(&str) -> Option<OsString>,
    restricted: bool,
) -> Result<Resolved, String> {
    let candidates = candidates(explicit, exe_dir, env, restricted);
    let ignored = restricted.then(|| explicit_path(explicit)).flatten();
    // Only a search with somewhere else to look skips what cannot run: an
    // explicit path, or the one place service mode allows, is the helper,
    // and its failure to start says why.
    let searching = !restricted && explicit_path(explicit).is_none();
    match first_file(&candidates, searching) {
        Some(path) => Ok(Resolved {
            // The exact file checked: `Command` would search `PATH` for a
            // bare relative name instead of taking the one found here.
            path: std::path::absolute(&path).unwrap_or(path),
            note: ignored.map(ignored_message),
        }),
        None => Err(not_found_message(explicit, &candidates, restricted)),
    }
}

fn first_file(candidates: &[PathBuf], executable_only: bool) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|path| path.is_file() && (!executable_only || may_execute(path)))
        .cloned()
}

/// Whether the file at `path` can be executed, as far as its permissions
/// tell: on Unix, any execute bit (owner, group or others — the search is
/// a best effort, and a file only someone else may run fails at its start,
/// reported); elsewhere every file is a candidate (`.exe` by its name).
fn may_execute(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

fn ignored_message(path: &str) -> String {
    format!("helper_path '{path}' is ignored in service mode; only the installed helper runs")
}

fn not_found_message(explicit: Option<&str>, candidates: &[PathBuf], restricted: bool) -> String {
    if restricted {
        let looked = candidates
            .first()
            .map_or_else(|| "nowhere".to_string(), |p| p.display().to_string());
        let mut message = format!(
            "{} not found next to the service executable (looked in: {looked}); \
             reinstall it there",
            helper_file_name()
        );
        if let Some(path) = explicit_path(explicit) {
            message.push_str("; ");
            message.push_str(&ignored_message(path));
        }
        return message;
    }
    match explicit_path(explicit) {
        Some(path) => format!("the tracker helper '{path}' (helper_path) is not a file"),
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
                "{} not found (looked in: {}); install it or set helper_path",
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
    fn an_explicit_path_is_the_only_candidate() {
        let env = env_of(&[("PATH", OsString::from("/usr/bin"))]);
        let found = candidates(Some(" /opt/x/tracker "), Some("/exe".into()), &env, false);
        assert_eq!(found, vec![PathBuf::from("/opt/x/tracker")]);
        // Empty means search.
        assert!(candidates(Some("  "), Some("/exe".into()), &env, false).len() > 1);
    }

    #[test]
    fn the_search_order_is_exe_library_engine_dir_then_path() {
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
        let found = candidates(None, Some(root.join("exe")), &env, false);
        let name = helper_file_name();
        let engine_dir = crate::bridge_loader::user_engine_dir(&env).unwrap();
        assert_eq!(
            found,
            vec![
                root.join("exe").join(&name),
                lib_dir.join(&name),
                engine_dir.join(&name),
                root.join("bin1").join(&name),
                root.join("bin2").join(&name),
            ]
        );
    }

    /// Service mode: whatever the options and the environment name, only the
    /// helper next to the service executable is a candidate.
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
        let env = env_of(&pairs);
        let exe = root.join("install");
        let only = vec![exe.join(helper_file_name())];
        assert_eq!(candidates(None, Some(exe.clone()), &env, true), only);
        assert_eq!(
            candidates(Some("/home/user/evil"), Some(exe.clone()), &env, true),
            only,
            "helper_path is ignored"
        );
        assert!(candidates(Some("/home/user/evil"), None, &env, true).is_empty());
    }

    /// The ignored `helper_path` is said, found or not.
    #[test]
    fn service_mode_reports_an_ignored_helper_path() {
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join("orender-tracker-resolve-service-found");
        std::fs::create_dir_all(&dir).unwrap();
        let installed = dir.join(helper_file_name());
        std::fs::write(&installed, b"").unwrap();
        let env = env_of(&[]);
        let found = resolve_in(Some("/elsewhere/tracker"), Some(dir.clone()), &env, true).unwrap();
        assert_eq!(found.path, installed);
        assert!(
            found
                .note
                .as_deref()
                .is_some_and(|n| n.contains("/elsewhere/tracker") && n.contains("service mode")),
            "{found:?}"
        );
        assert_eq!(
            resolve_in(None, Some(dir.clone()), &env, true)
                .unwrap()
                .note,
            None
        );
        std::fs::remove_dir_all(&dir).unwrap();

        let missing = resolve_in(Some("/elsewhere/tracker"), Some(dir), &env, true).unwrap_err();
        assert!(
            missing.contains("service") && missing.contains("/elsewhere/tracker"),
            "{missing}"
        );
    }

    /// A relative explicit path names the file in the working directory,
    /// launched by its absolute path rather than searched for in `PATH`.
    #[test]
    fn the_file_found_is_returned_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join("orender-tracker-resolve-relative");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(helper_file_name());
        std::fs::write(&file, b"").unwrap();
        // Relative to the working directory, without touching it.
        let relative = pathdiff(&file, &cwd);
        let found =
            resolve_in(Some(relative.to_str().unwrap()), None, &env_of(&[]), false).unwrap();
        assert!(found.path.is_absolute(), "{found:?}");
        assert_eq!(
            found.path.canonicalize().unwrap(),
            file.canonicalize().unwrap()
        );
        std::fs::remove_dir_all(&dir).unwrap();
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
    /// further on in the search; named explicitly, it is still the one.
    #[cfg(unix)]
    #[test]
    fn the_search_skips_files_that_cannot_run() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join("orender-tracker-resolve-not-executable");
        let _ = std::fs::remove_dir_all(&root);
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

        let found = resolve_in(None, Some(exe_dir.clone()), &env, false).unwrap();
        assert_eq!(found.path, working);
        // Nothing runnable anywhere: not found.
        std::fs::set_permissions(&working, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(resolve_in(None, Some(exe_dir.clone()), &env, false).is_err());
        // Named explicitly, it is taken (and fails at its start, reported).
        let explicit = resolve_in(stray.to_str(), Some(exe_dir), &env, false).unwrap();
        assert_eq!(explicit.path, stray);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn duplicates_keep_their_first_place() {
        let dir = PathBuf::from("/same");
        let env = env_of(&[("PATH", dir.clone().into_os_string())]);
        let found = candidates(None, Some(dir.clone()), &env, false);
        assert_eq!(found, vec![dir.join(helper_file_name())]);
    }

    #[test]
    fn a_missing_helper_names_where_it_was_looked_for() {
        let explicit = not_found_message(Some("/nope/tracker"), &[], false);
        assert!(explicit.contains("/nope/tracker"), "{explicit}");
        let searched = not_found_message(None, &[PathBuf::from("/a/omniphony-tracker")], false);
        assert!(searched.contains("/a/omniphony-tracker"), "{searched}");
        assert!(
            resolve_in(
                Some("/definitely/not/here/omniphony-tracker"),
                None,
                &env_of(&[]),
                false
            )
            .is_err()
        );
    }
}
