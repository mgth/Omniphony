//! Helpers shared by the tests that run the `orender` binary.

use std::path::{Path, PathBuf};

/// The reference bridge cdylib, which the dev-dependency on
/// `reference_bridge` builds for this run: beside the binary or in `deps/`,
/// or in `build/reference_bridge/<hash>/out/` with the build-dir layout of
/// cargo 1.100. The most recent of several wins.
pub fn reference_bridge_path() -> PathBuf {
    let dir = Path::new(env!("CARGO_BIN_EXE_orender"))
        .parent()
        .expect("binary directory");
    let name = format!(
        "{}reference_bridge{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let mut built = vec![dir.join("deps").join(&name), dir.join(&name)];
    if let Ok(entries) = std::fs::read_dir(dir.join("build").join("reference_bridge")) {
        built.extend(entries.flatten().map(|e| e.path().join("out").join(&name)));
    }
    built
        .into_iter()
        .filter(|path| path.is_file())
        .max_by_key(|path| path.metadata().and_then(|m| m.modified()).ok())
        .unwrap_or_else(|| panic!("reference bridge {name} not built in {}", dir.display()))
}
