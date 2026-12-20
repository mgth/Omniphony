//! `--save-config` over a live handoff (mgth/Omniphony#935): the handoff names
//! the profile the previous instance ran, which the file may not have
//! active, so the command line saves that profile, as the file's active one,
//! and keeps the file's other profiles as the file has them then, edits made
//! after the handoff included.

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
    for dirty in [true, false] {
        let dir = renderer::test_support::TempDir::new(&format!(
            "orender-cli-save-running-profile-{dirty}"
        ));
        let path = dir.join("config.yaml");
        std::fs::write(
            &path,
            "active_profile: b\nrender:\n  future_key: of_b\nprofiles:\n  a:\n    future_key: of_a\n",
        )
        .unwrap();
        // The previous instance ran `a` over the file active on `b`, and
        // handed it over, with unsaved state or without.
        let control = renderer::test_support::fixture_control();
        control.set_config_path(path.clone());
        control.set_config_status(Some("loaded".into()));
        control.set_profiles_info(ProfilesInfo {
            active: "a".into(),
            names: vec!["a".into(), "b".into()],
        });
        if dirty {
            control.mark_dirty();
        }
        runtime_control::persist::save_live_config_to_path(
            &control,
            None,
            &path,
            &live_sidecar_path(&path),
        )
        .expect("handoff");
        // The user then edits the file: `b` changed, `c` added.
        let mut file = Config::load(&path).unwrap();
        file.render.as_mut().unwrap().extra.insert(
            "future_key".into(),
            serde_yaml_ng::Value::String("of_b2".into()),
        );
        file.create_profile("c").unwrap();
        file.save(&path).unwrap();

        let (config, restored) = Config::load_or_default_with_live(&path);
        assert_eq!(restored, dirty);
        let parsed = ParsedCli::parse_from(["orender", "render"]).expect("parse render args");
        let args = match parsed.cli.command {
            Commands::Render(ref a) => a.clone(),
            _ => unreachable!("explicit render subcommand"),
        };
        let out = effective_to_config(&args, &parsed.render_sources(), &parsed.cli, Some(&config))
            .expect("build config");

        assert_eq!(out.active_profile_name(), "a", "dirty {dirty}");
        assert_eq!(
            own_key(out.render.as_ref()).as_deref(),
            Some("of_a"),
            "dirty {dirty}"
        );
        assert_eq!(
            own_key(out.profiles.get("b")).as_deref(),
            Some("of_b2"),
            "dirty {dirty}: b as the file has it now"
        );
        assert!(out.profiles.contains_key("c"), "dirty {dirty}: c kept");
        renderer::config::discard_live_sidecar(&path);
    }
}

/// `--save-config` over a handoff whose file was removed since saves the
/// profile it ran alone: the other profiles and top-level keys of the file
/// it was taken over went with that file.
#[cfg(test)]
#[test]
fn save_config_over_a_handoff_of_a_removed_file_saves_its_profile_alone() {
    for dirty in [true, false] {
        let dir = renderer::test_support::TempDir::new(&format!(
            "orender-cli-save-removed-handoff-{dirty}"
        ));
        let path = dir.join("config.yaml");
        std::fs::write(
            &path,
            "obsolete_key: gone\nactive_profile: b\nrender:\n  future_key: of_b\nprofiles:\n  a:\n    future_key: of_a\n",
        )
        .unwrap();
        let control = renderer::test_support::fixture_control();
        control.set_config_path(path.clone());
        control.set_config_status(Some("loaded".into()));
        control.set_profiles_info(ProfilesInfo {
            active: "a".into(),
            names: vec!["a".into(), "b".into()],
        });
        if dirty {
            control.mark_dirty();
        }
        runtime_control::persist::save_live_config_to_path(
            &control,
            None,
            &path,
            &live_sidecar_path(&path),
        )
        .expect("handoff");
        std::fs::remove_file(&path).unwrap();

        let (config, restored) = Config::load_or_default_with_live(&path);
        assert!(restored, "dirty {dirty}: the handoff holds it alone");
        let parsed = ParsedCli::parse_from(["orender", "render"]).expect("parse render args");
        let args = match parsed.cli.command {
            Commands::Render(ref a) => a.clone(),
            _ => unreachable!("explicit render subcommand"),
        };
        let out = effective_to_config(&args, &parsed.render_sources(), &parsed.cli, Some(&config))
            .expect("build config");

        assert_eq!(out.active_profile_name(), "a", "dirty {dirty}");
        assert_eq!(
            own_key(out.render.as_ref()).as_deref(),
            Some("of_a"),
            "dirty {dirty}"
        );
        assert_eq!(
            out.profile_names(),
            ["a"],
            "dirty {dirty}: b went with the file"
        );
        assert!(
            !out.extra.contains_key("obsolete_key"),
            "dirty {dirty}: the file's keys went with it"
        );
        renderer::config::discard_live_sidecar(&path);
        renderer::config::clear_live_overlay_cache(&path);
    }
}
