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
//! Resolved on the supervisor's thread at each start, never on the audio
//! path, so a helper installed while the engine runs is found at the next
//! retry.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The helper's file name on this platform.
pub fn helper_file_name() -> String {
    format!("omniphony-tracker{}", std::env::consts::EXE_SUFFIX)
}

/// The places [`resolve`] tries, in order. `exe_dir` and `env` are passed in
/// so the order is testable without touching the process.
pub fn candidates(
    explicit: Option<&str>,
    exe_dir: Option<PathBuf>,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    if let Some(path) = explicit.map(str::trim).filter(|p| !p.is_empty()) {
        return vec![PathBuf::from(path)];
    }
    let name = helper_file_name();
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

/// The helper to run, or the message saying where it was looked for.
pub fn resolve(explicit: Option<&str>) -> Result<PathBuf, String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let candidates = candidates(explicit, exe_dir, &|key| std::env::var_os(key));
    first_file(&candidates).ok_or_else(|| not_found_message(explicit, &candidates))
}

fn first_file(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|path| path.is_file()).cloned()
}

fn not_found_message(explicit: Option<&str>, candidates: &[PathBuf]) -> String {
    match explicit.map(str::trim).filter(|p| !p.is_empty()) {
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
        let found = candidates(Some(" /opt/x/tracker "), Some("/exe".into()), &env);
        assert_eq!(found, vec![PathBuf::from("/opt/x/tracker")]);
        // Empty means search.
        assert!(candidates(Some("  "), Some("/exe".into()), &env).len() > 1);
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
        let found = candidates(None, Some(root.join("exe")), &env);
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

    #[test]
    fn duplicates_keep_their_first_place() {
        let dir = PathBuf::from("/same");
        let env = env_of(&[("PATH", dir.clone().into_os_string())]);
        let found = candidates(None, Some(dir.clone()), &env);
        assert_eq!(found, vec![dir.join(helper_file_name())]);
    }

    #[test]
    fn a_missing_helper_names_where_it_was_looked_for() {
        let explicit = not_found_message(Some("/nope/tracker"), &[]);
        assert!(explicit.contains("/nope/tracker"), "{explicit}");
        let searched = not_found_message(None, &[PathBuf::from("/a/omniphony-tracker")]);
        assert!(searched.contains("/a/omniphony-tracker"), "{searched}");
        assert!(resolve(Some("/definitely/not/here/omniphony-tracker")).is_err());
    }
}
