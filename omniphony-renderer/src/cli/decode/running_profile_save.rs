//! `--save-config` over a live handoff (mgth/Omniphony#935): the handoff names
//! the profile the previous instance ran, which the file may not have
//! active, so the command line saves that profile, as the file's active one,
//! and keeps the file's other profiles, as the handoff carried them.

use super::config_resolution::effective_to_config;
use crate::cli::command::{Commands, ParsedCli};
use renderer::config::{Config, live_sidecar_path};
use renderer::live_params::ProfilesInfo;

fn own_key(render: Option<&renderer::config::RenderConfig>) -> Option<String> {
    render
        .and_then(|r| r.extra.get("future_key"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

// `cfg(test)` on the item too: the persistence tripwire scans this file as
// source and skips test items only by their own attribute.
#[cfg(test)]
#[test]
fn save_config_over_a_handoff_saves_the_profile_it_ran() {
    let dir = renderer::test_support::TempDir::new("orender-cli-save-running-profile");
    let path = dir.join("config.yaml");
    std::fs::write(
        &path,
        "active_profile: b\nrender:\n  future_key: of_b\nprofiles:\n  a:\n    future_key: of_a\n",
    )
    .unwrap();
    // The previous instance ran `a` over the file active on `b`, and handed
    // its unsaved state over.
    let control = renderer::test_support::fixture_control();
    control.set_config_path(path.clone());
    control.set_profiles_info(ProfilesInfo {
        active: "a".into(),
        names: vec!["a".into(), "b".into()],
    });
    control.mark_dirty();
    runtime_control::persist::save_live_config_to_path(
        &control,
        None,
        &path,
        &live_sidecar_path(&path),
    )
    .expect("handoff");

    let (config, restored) = Config::load_or_default_with_live(&path);
    assert!(restored);
    let parsed = ParsedCli::parse_from(["orender", "render"]).expect("parse render args");
    let args = match parsed.cli.command {
        Commands::Render(ref a) => a.clone(),
        _ => unreachable!("explicit render subcommand"),
    };
    let out = effective_to_config(&args, &parsed.render_sources(), &parsed.cli, Some(&config))
        .expect("build config");

    assert_eq!(out.active_profile_name(), "a");
    assert_eq!(own_key(out.render.as_ref()).as_deref(), Some("of_a"));
    assert_eq!(own_key(out.profiles.get("b")).as_deref(), Some("of_b"));
    renderer::config::discard_live_sidecar(&path);
}
