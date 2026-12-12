//! Deploy the engine library (liborender) a shipped Studio carries to the
//! per-user location external consumers search at runtime.
//!
//! A release archive or installer of the native Studio carries the engine
//! library built from the same commit as its `orender`, under `engine/` in
//! its resource directory (see [`crate::host::bundle`]). On startup it is
//! copied to `<local data>/omniphony/lib/`, the path the forked mpv's loader
//! probes after `--ad-orender-library` / `$ORENDER_LIBRARY` and before its own
//! bundled fallback (`common/orender_dl.c` in mpv-omniphony), so updating
//! Studio updates the engine every consumer uses, with no mpv rebuild:
//!
//! - Linux: `$XDG_DATA_HOME/omniphony/lib/` (default `~/.local/share`)
//! - macOS: `~/Library/Application Support/omniphony/lib/`
//! - Windows: `%LOCALAPPDATA%\omniphony\lib\`
//!
//! Ported from the Tauri host's `engine_deploy.rs` (#677). A system package
//! (AUR) ships no `engine/` directory: its engine library is the `orender`
//! package's, found by the loader on the system path, and nothing is copied.
//!
//! Deployment is best-effort and must never block startup: the copy only
//! happens when the bytes differ (upgrade), goes through a temp file + rename
//! so a consumer never sees a half-written library, and failures (e.g. the
//! DLL locked by a running mpv on Windows) are logged and retried on the next
//! launch.

use std::fs;
use std::path::{Path, PathBuf};

/// Copy every file of `<resource_dir>/engine/` to the per-user library
/// directory. Nothing to do for a checkout build (no resource directory) or a
/// system package (no `engine/`).
pub fn deploy(resource_dir: Option<&Path>) {
    let Some(src_dir) = resource_dir.map(|dir| dir.join("engine")) else {
        log::debug!("engine deploy: no resource directory; skipping");
        return;
    };
    if !src_dir.is_dir() {
        log::debug!("engine deploy: no bundled engine at {src_dir:?}; skipping");
        return;
    }
    let Some(dest_dir) = user_lib_dir() else {
        log::warn!("engine deploy: no local data directory; skipping");
        return;
    };
    deploy_dir(&src_dir, &dest_dir);
}

/// `<local data>/omniphony/lib`, resolved the way mpv's loader resolves it.
fn user_lib_dir() -> Option<PathBuf> {
    local_data_dir().map(|dir| dir.join("omniphony").join("lib"))
}

fn local_data_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_os = "windows") {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        home.map(|home| home.join("Library/Application Support"))
    } else {
        // The loader takes any non-empty XDG_DATA_HOME.
        std::env::var_os("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.map(|home| home.join(".local/share")))
    }
}

fn deploy_dir(src_dir: &Path, dest_dir: &Path) {
    let entries = match fs::read_dir(src_dir) {
        Ok(entries) => entries,
        Err(e) => {
            log::warn!("engine deploy: cannot read {src_dir:?}: {e}");
            return;
        }
    };
    // Before any file is compared: an engine that is up to date leaves its
    // folder untouched below, and the folder must be put right all the same.
    if dest_dir.is_dir() {
        if let Err(e) = keep_app_dirs_to_owner(dest_dir) {
            log::warn!("engine deploy: {dest_dir:?}: {e}");
        }
    }
    for entry in entries.flatten() {
        let src = entry.path();
        if !src.is_file() {
            continue;
        }
        let Some(name) = src.file_name() else {
            continue;
        };
        if let Err(e) = deploy_one(&src, &dest_dir.join(name)) {
            log::warn!("engine deploy: {src:?} -> {dest_dir:?}: {e}");
        }
    }
}

/// The application's folder under the local data directory: the engine
/// folder is `<local data>/omniphony/lib` ([`user_lib_dir`]).
const APP_DIR: &str = "omniphony";

/// [`keep_to_owner`] for the folders that are the application's own on the
/// way to the engine folder `lib_dir`: the engine folder, and the
/// `omniphony` folder holding it. `create_dir_all` makes both on a first
/// start, and the engine judges every folder on a bridge's path. What is
/// above them is the user's data directory, their choice, and is left alone.
fn keep_app_dirs_to_owner(lib_dir: &Path) -> std::io::Result<()> {
    keep_to_owner(lib_dir)?;
    match lib_dir.parent() {
        Some(app) if app.file_name().is_some_and(|name| name == APP_DIR) => keep_to_owner(app),
        _ => Ok(()),
    }
}

/// Take group and other write access off a folder of the application. The
/// engine loads its bridges from the engine folder, and refuses one whose
/// path goes through a folder a group or every user may write (a umask of
/// 002 makes them so): they are Studio's own folders, kept to their owner.
/// Nothing to do off Unix.
fn keep_to_owner(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir)?.permissions().mode();
        if mode & 0o022 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode & !0o022))?;
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn deploy_one(src: &Path, dest: &Path) -> std::io::Result<()> {
    let src_bytes = fs::read(src)?;
    // Copy only when the content actually changed, so an unchanged engine
    // never touches the file a consumer may have open.
    if fs::read(dest).is_ok_and(|dest_bytes| dest_bytes == src_bytes) {
        log::info!("engine deploy: {dest:?} up to date");
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
        keep_app_dirs_to_owner(parent)?;
    }
    // Temp file + rename: atomic on the same filesystem, so a consumer either
    // sees the old library or the new one, never a torn write.
    let tmp = dest.with_extension("tmp-deploy");
    fs::write(&tmp, &src_bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    match fs::rename(&tmp, dest) {
        Ok(()) => {
            log::info!("engine deploy: installed {dest:?}");
            Ok(())
        }
        Err(e) => {
            // Windows: rename-over fails while the DLL is loaded by a running
            // mpv. Leave things as they were; the next launch retries.
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "studio-engine-deploy-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copies_the_engine_and_creates_the_directory() {
        let root = tmp("copy");
        let src = root.join("engine");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("liborender.so.1"), b"v1").unwrap();
        let dest = root.join("share/omniphony/lib");

        deploy_dir(&src, &dest);

        assert_eq!(fs::read(dest.join("liborender.so.1")).unwrap(), b"v1");
        assert!(!dest.join("liborender.tmp-deploy").exists());
        // Both folders the deploy made are the owner's alone, whatever the
        // umask of the process.
        #[cfg(unix)]
        for dir in [&dest, &root.join("share/omniphony")] {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o022, 0, "{dir:?}: {mode:o}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A first start under a umask of 002 leaves every folder it makes at
    /// 0775. The two that are the application's are put right, on that
    /// start and on one that finds them so; the data directory above them
    /// is the user's and keeps its mode.
    #[cfg(unix)]
    #[test]
    fn both_application_folders_are_kept_to_their_owner() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |dir: &Path| fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        let open = |dir: &Path| fs::set_permissions(dir, fs::Permissions::from_mode(0o775));
        let root = tmp("appdirs");
        let src = root.join("engine");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("liborender.so.1"), b"v1").unwrap();
        let data = root.join("share");
        let app = data.join("omniphony");
        let lib = app.join("lib");

        // The application folder exists as a umask of 002 made it, the
        // engine folder does not yet.
        fs::create_dir_all(&app).unwrap();
        open(&data).unwrap();
        open(&app).unwrap();
        deploy_dir(&src, &lib);
        assert_eq!(mode(&app), 0o755);
        assert_eq!(mode(&lib) & 0o022, 0);
        assert_eq!(mode(&data), 0o775, "the user's data directory");

        // Both at 0775 and the engine up to date: nothing is copied, both
        // are still put right.
        open(&app).unwrap();
        open(&lib).unwrap();
        deploy_dir(&src, &lib);
        assert_eq!(mode(&app), 0o755);
        assert_eq!(mode(&lib), 0o755);
        assert_eq!(mode(&data), 0o775, "the user's data directory");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn replaces_an_older_engine_and_leaves_an_identical_one_alone() {
        let root = tmp("upgrade");
        let src = root.join("engine");
        let dest = root.join("lib");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(src.join("orender.dll"), b"new").unwrap();
        fs::write(dest.join("orender.dll"), b"old").unwrap();

        deploy_dir(&src, &dest);
        assert_eq!(fs::read(dest.join("orender.dll")).unwrap(), b"new");

        // Up to date: the file is not rewritten (its mtime stays put).
        let before = fs::metadata(dest.join("orender.dll"))
            .unwrap()
            .modified()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // A folder an earlier Studio made under a umask of 002: put right
        // even though no file needs copying.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o775)).unwrap();
        }
        deploy_dir(&src, &dest);
        let after = fs::metadata(dest.join("orender.dll"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(before, after);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dest).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "{mode:o}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_build_without_a_bundled_engine_deploys_nothing() {
        let root = tmp("none");
        // A resource directory without `engine/` (a system package) and no
        // resource directory at all (a checkout build) both return quietly.
        deploy(Some(&root));
        deploy(None);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }
}
