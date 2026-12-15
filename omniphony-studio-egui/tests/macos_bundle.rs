//! The macOS .app's Info.plist carries the Bluetooth usage text.
//!
//! The Studio starts `orender`, which starts the `omniphony-tracker` helper for
//! a Bluetooth head tracker. macOS holds the Studio's bundle responsible for
//! that Bluetooth use, and kills a process that uses Bluetooth for a bundle
//! whose Info.plist does not say why (`NSBluetoothAlwaysUsageDescription`).
//! cargo-packager writes the Info.plist and merges the keys of the template
//! `info-plist-path` names. `scripts/package.sh` checks the key in the built
//! .app, but only a release packages one: this test keeps the template and
//! its wiring in place on every platform, so a change that loses either fails
//! here first. It reads the template as text: that the key is a top-level
//! one of a well-formed plist (the only kind cargo-packager merges) is
//! `plutil`'s check, in the macOS CI job.

use std::path::Path;

const KEY: &str = "NSBluetoothAlwaysUsageDescription";

/// The value of `key = "…"` in the `[section]` table of a TOML text: enough
/// for a manifest key that is a plain string on its own line.
fn toml_string(text: &str, section: &str, key: &str) -> Option<String> {
    let header = format!("[{section}]");
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == header;
            continue;
        }
        if !inside {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.trim() == key {
            let value = value.trim();
            return value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .map(str::to_owned);
        }
    }
    None
}

/// The `<string>` that follows `<key>{key}</key>` in a plist's XML, if any.
fn plist_string<'a>(xml: &'a str, key: &str) -> Option<&'a str> {
    let after_key = xml.split_once(&format!("<key>{key}</key>"))?.1;
    let value = after_key.trim_start().strip_prefix("<string>")?;
    Some(value.split_once("</string>")?.0)
}

#[test]
fn the_macos_bundle_says_why_it_uses_bluetooth() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = std::fs::read_to_string(crate_dir.join("Cargo.toml")).unwrap();
    let template = toml_string(
        &manifest,
        "package.metadata.packager.macos",
        "info-plist-path",
    )
    .expect("Cargo.toml's [package.metadata.packager.macos] names an info-plist-path");
    let path = crate_dir.join(&template);
    let xml = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("the Info.plist template {}: {e}", path.display()));
    assert_eq!(
        xml.matches(&format!("<key>{KEY}</key>")).count(),
        1,
        "{} sets {KEY} once",
        path.display()
    );
    let text = plist_string(&xml, KEY)
        .unwrap_or_else(|| panic!("{KEY} in {} is a <string>", path.display()));
    assert!(
        !text.trim().is_empty(),
        "{KEY} in {} says why",
        path.display()
    );
}

#[test]
fn the_readers_find_what_they_are_given() {
    let toml = "[a]\nx = \"1\"\n[b.c]\n# note\ny = \"two\"\n[d]\ny = \"3\"\n";
    assert_eq!(toml_string(toml, "b.c", "y").as_deref(), Some("two"));
    assert_eq!(toml_string(toml, "b.c", "x"), None);
    assert_eq!(toml_string(toml, "e", "y"), None);
    let xml = "<dict>\n\t<key>K</key>\n\t<string>why</string>\n\t<key>E</key>\n\t<string></string>\n</dict>";
    assert_eq!(plist_string(xml, "K"), Some("why"));
    assert_eq!(plist_string(xml, "E"), Some(""));
    assert_eq!(plist_string(xml, "M"), None);
    assert_eq!(plist_string("<key>K</key><true/>", "K"), None);
}
