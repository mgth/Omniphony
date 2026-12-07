//! The speaker layout a profile's render section plays on, one rule for
//! every path that installs a section: an engine start, a reload of the
//! file (and a standby resume, which re-reads it), and a profile switch.
//! See docs/config-profiles.md, "Speaker layout".

use std::path::Path;

use anyhow::Result;
use renderer::config::RenderConfig;
use renderer::speaker_layout::SpeakerLayout;

/// Why a section's layout is being chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutChoice {
    /// An engine start, a reload, a standby resume: the host's explicit
    /// layout wins over the section's own.
    Start,
    /// A switch to another profile: the target's own layout wins, and the
    /// host's explicit layout only stands in for a target without one.
    Switch,
}

/// Where a layout comes from, in the order [`resolve_layout`] tries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source<'a> {
    Host,
    Link(&'a Path),
    Embedded,
}

/// The layout `render` plays on, chosen as `choice` says, fitted to the
/// scale the section's room stores ([`RenderConfig::fit_layout_to_room`]).
///
/// - `host`: the layout this host was given explicitly (the mpv layout
///   option, the CLI's `--speaker-layout`), if any.
/// - The section's own layout: the file it links (`speaker_layout`) before
///   the one it embeds (`current_layout`), as a CLI start has always read
///   a section that has both.
/// - Neither: 7.1.4.
///
/// [`LayoutChoice::Start`]: host, link, embedded, 7.1.4.
/// [`LayoutChoice::Switch`]: link, embedded, host, 7.1.4.
///
/// A linked file that does not load is logged and skipped when the section
/// embeds a layout, which then plays. Without one it is an error, so a
/// switch or a reload refuses the profile rather than half-apply it, and a
/// start fails; `skip_unloadable` logs it and tries the next source
/// instead (a runtime that exists to report another error).
pub fn resolve_layout(
    render: Option<&RenderConfig>,
    host: Option<&SpeakerLayout>,
    choice: LayoutChoice,
    skip_unloadable: bool,
) -> Result<SpeakerLayout> {
    let link = render
        .and_then(|r| r.speaker_layout.as_deref())
        .map(Source::Link);
    let embedded = render
        .and_then(|r| r.current_layout.as_ref())
        .map(|_| Source::Embedded);
    let host_source = host.map(|_| Source::Host);
    let order = match choice {
        LayoutChoice::Start => [host_source, link, embedded],
        LayoutChoice::Switch => [link, embedded, host_source],
    };
    // Why the sources tried before the one chosen did not play.
    let mut passed: Vec<String> = Vec::new();
    let mut layout = None;
    for source in order.into_iter().flatten() {
        let found = match source {
            Source::Host => host.cloned(),
            Source::Embedded => render.and_then(|r| r.current_layout.clone()),
            Source::Link(path) => match SpeakerLayout::from_file(path) {
                Ok(loaded) => Some(loaded),
                // The section's embedded layout stands in for a link that
                // no longer loads (a file moved since it was written).
                Err(e) if skip_unloadable || embedded.is_some() => {
                    log::warn!(
                        "speaker layout '{}' did not load ({e:#}); trying the next layout",
                        path.display()
                    );
                    passed.push(format!("layout '{}' failed to load: {e}", path.display()));
                    None
                }
                Err(e) => {
                    anyhow::bail!("layout '{}' failed to load: {e}", path.display())
                }
            },
        };
        let Some(found) = found else {
            continue;
        };
        match check_playable(&found) {
            Ok(()) => {
                layout = Some(found);
                break;
            }
            // A runtime that exists to report another error plays the next
            // layout, down to 7.1.4.
            Err(e) if skip_unloadable => {
                log::warn!("{e:#}; trying the next layout");
                passed.push(format!("{e:#}"));
            }
            Err(e) => {
                passed.push(format!("{e:#}"));
                anyhow::bail!("no playable speaker layout: {}", passed.join("; "))
            }
        }
    }
    let mut layout = match layout {
        Some(layout) => layout,
        None => SpeakerLayout::preset("7.1.4")?,
    };
    if let Some(render) = render {
        render.fit_layout_to_room(&mut layout);
    }
    Ok(layout)
}

/// Whether the renderer can play `layout`: it needs a speaker. One or two
/// play through the degenerate panner (a mono or stereo layout a client
/// applied and saved), so this is not [`SpeakerLayout::validate`], whose
/// three-speaker floor only a layout file is held to as it loads (a rule
/// older than that panner). An embedded layout was never checked as it
/// loads: one with no speaker is an error wherever it is chosen (a start
/// fails, a switch or a reload is refused, a CLI save that would keep it is
/// refused), not a host playing no channel; the decoder-less runtime plays
/// the next layout instead. Its other rules (angle ranges, unique names)
/// are not applied either: a layout that played before keeps playing.
pub fn check_playable(layout: &SpeakerLayout) -> Result<()> {
    if layout.speakers.is_empty() {
        anyhow::bail!("speaker layout has no speaker");
    }
    Ok(())
}

/// The host's explicit layout, from the path a host was started with.
/// `None` when the path is not the host's own (the CLI merges a profile's
/// link into the same argument) or does not load and `skip_unloadable`.
pub fn host_layout_from_path(
    path: Option<&Path>,
    from_host: bool,
    skip_unloadable: bool,
) -> Result<Option<SpeakerLayout>> {
    let Some(path) = path.filter(|_| from_host) else {
        return Ok(None);
    };
    match SpeakerLayout::from_file(path) {
        Ok(layout) => Ok(Some(layout)),
        Err(e) if skip_unloadable => {
            log::warn!(
                "speaker layout '{}' did not load ({e:#}); the configured layout is used",
                path.display()
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The section a start resolves its layout from: `render`, with the path
/// the host was started with as its link when that path is not the host's
/// own (the CLI merges the profile's link into `--speaker-layout`).
pub fn start_section(
    render: Option<&RenderConfig>,
    path: Option<&Path>,
    from_host: bool,
) -> Option<RenderConfig> {
    let mut section = render.cloned();
    if let Some(path) = path.filter(|_| !from_host) {
        section.get_or_insert_with(Default::default).speaker_layout = Some(path.to_path_buf());
    }
    section
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(preset: &str) -> SpeakerLayout {
        SpeakerLayout::preset(preset).unwrap()
    }

    /// Every source of a layout, on each choice: which one plays.
    #[test]
    fn one_rule_for_every_source_and_path() {
        let dir =
            std::env::temp_dir().join(format!("orender-layout-choice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let linked = dir.join("linked.yaml");
        layout("5.1").save_to_file(&linked).unwrap();
        let host = layout("7.1");
        let names = |l: SpeakerLayout| -> Vec<String> {
            l.speaker_names().iter().map(|n| n.to_string()).collect()
        };
        let section = |link: bool, embedded: bool| RenderConfig {
            speaker_layout: link.then(|| linked.clone()),
            current_layout: embedded.then(|| layout("9.1.6")),
            ..Default::default()
        };
        use LayoutChoice::{Start, Switch};
        // (link, embedded, host, choice) -> preset expected.
        for (link, embedded, with_host, choice, expected) in [
            (false, false, false, Start, "7.1.4"),
            (false, false, false, Switch, "7.1.4"),
            (false, false, true, Start, "7.1"),
            (false, false, true, Switch, "7.1"),
            (false, true, false, Start, "9.1.6"),
            (false, true, false, Switch, "9.1.6"),
            (false, true, true, Start, "7.1"),
            (false, true, true, Switch, "9.1.6"),
            (true, false, false, Start, "5.1"),
            (true, false, false, Switch, "5.1"),
            (true, false, true, Start, "7.1"),
            (true, false, true, Switch, "5.1"),
            // Both: the link, as a CLI start reads it.
            (true, true, false, Start, "5.1"),
            (true, true, false, Switch, "5.1"),
            (true, true, true, Start, "7.1"),
            (true, true, true, Switch, "5.1"),
        ] {
            let render = section(link, embedded);
            let got =
                resolve_layout(Some(&render), with_host.then_some(&host), choice, false).unwrap();
            assert_eq!(
                names(got),
                names(layout(expected)),
                "link {link} embedded {embedded} host {with_host} {choice:?}"
            );
        }
        // An embedded layout without a speaker is an error, never a
        // stand-in: on its own, or behind a link that no longer loads. The
        // decoder-less runtime plays the next layout instead (the host's,
        // else 7.1.4).
        for (link, speakers) in [(None, 0), (Some(dir.join("gone.yaml")), 0)] {
            let mut empty = layout("9.1.6");
            empty.speakers.truncate(speakers);
            let render = RenderConfig {
                speaker_layout: link,
                current_layout: Some(empty),
                ..Default::default()
            };
            for choice in [Start, Switch] {
                assert!(
                    resolve_layout(Some(&render), None, choice, false).is_err(),
                    "{speakers} {choice:?}"
                );
                assert_eq!(
                    names(resolve_layout(Some(&render), None, choice, true).unwrap()),
                    names(layout("7.1.4")),
                    "{speakers} {choice:?} skipped"
                );
            }
        }
        // A mono or a stereo layout plays wherever it is chosen, on its own
        // or behind a link that no longer loads, in either mode.
        for (link, speakers) in [(None, 1), (None, 2), (Some(dir.join("gone.yaml")), 1)] {
            let mut small = layout("9.1.6");
            small.speakers.truncate(speakers);
            let render = RenderConfig {
                speaker_layout: link,
                current_layout: Some(small.clone()),
                ..Default::default()
            };
            for choice in [Start, Switch] {
                for skip in [false, true] {
                    assert_eq!(
                        names(resolve_layout(Some(&render), None, choice, skip).unwrap()),
                        names(small.clone()),
                        "{speakers} {choice:?} {skip}"
                    );
                }
            }
        }
        // No section at all: the host's, else 7.1.4.
        assert_eq!(
            names(resolve_layout(None, Some(&host), Switch, false).unwrap()),
            names(host.clone())
        );
        let gone = RenderConfig {
            speaker_layout: Some(dir.join("gone.yaml")),
            current_layout: Some(layout("9.1.6")),
            ..Default::default()
        };
        // A link that no longer loads: the embedded layout stands in, on
        // either choice; without one, refused, or skipped when asked.
        for choice in [Start, Switch] {
            assert_eq!(
                names(resolve_layout(Some(&gone), None, choice, false).unwrap()),
                names(layout("9.1.6")),
                "{choice:?}"
            );
        }
        let gone_alone = RenderConfig {
            current_layout: None,
            ..gone.clone()
        };
        for choice in [Start, Switch] {
            assert!(resolve_layout(Some(&gone_alone), None, choice, false).is_err());
            assert_eq!(
                names(resolve_layout(Some(&gone_alone), Some(&host), choice, true).unwrap()),
                names(host.clone())
            );
        }
        assert_eq!(
            names(resolve_layout(Some(&gone_alone), None, Start, true).unwrap()),
            names(layout("7.1.4"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A CLI start: the path it was given is the host's when the flag was,
    /// else the profile's link.
    #[test]
    fn a_cli_path_is_the_hosts_only_when_given_as_a_flag() {
        let dir = std::env::temp_dir().join(format!("orender-layout-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("five-one.yaml");
        layout("5.1").save_to_file(&path).unwrap();
        let embedded = RenderConfig {
            current_layout: Some(layout("9.1.6")),
            ..Default::default()
        };
        for (from_host, expected_host) in [(true, true), (false, false)] {
            let host = host_layout_from_path(Some(&path), from_host, false).unwrap();
            assert_eq!(host.is_some(), expected_host);
            let section = start_section(Some(&embedded), Some(&path), from_host);
            // Either way a start plays 5.1: the host's, or the link before
            // the embedded layout.
            let got = resolve_layout(section.as_ref(), host.as_ref(), LayoutChoice::Start, false)
                .unwrap();
            assert_eq!(got.speaker_names(), layout("5.1").speaker_names());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// A room kept in ratios with a scale of its own (`room_scale_m`) is
    /// played at that scale whichever layout is chosen (7.1.4, a link that
    /// loads with or without an embedded layout behind it, the host's, the
    /// embedded one), on a start and on a switch; a section without one
    /// plays each layout at its own radius, as before.
    #[test]
    fn the_stored_room_scale_fits_every_layout_source() {
        let dir = std::env::temp_dir().join(format!("orender-layout-scale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let linked = dir.join("linked.yaml");
        let at = |preset: &str, radius_m: f32| {
            let mut l = layout(preset);
            l.radius_m = radius_m;
            l
        };
        at("5.1", 1.0).save_to_file(&linked).unwrap();
        let host = at("7.1", 1.5);
        for scale in [Some(4.0), None] {
            for source in ["implicit", "link", "restored link", "host", "embedded"] {
                let render = RenderConfig {
                    room_ratio: Some("2,3,1".into()),
                    room_scale_m: scale,
                    speaker_layout: matches!(source, "link" | "restored link")
                        .then(|| linked.clone()),
                    current_layout: matches!(source, "embedded" | "restored link")
                        .then(|| at("9.1.6", 2.0)),
                    ..Default::default()
                };
                let own = match source {
                    "implicit" => layout("7.1.4").radius_m,
                    "link" | "restored link" => 1.0,
                    "host" => 1.5,
                    _ => 2.0,
                };
                for choice in [LayoutChoice::Start, LayoutChoice::Switch] {
                    let got = resolve_layout(
                        Some(&render),
                        (source == "host").then_some(&host),
                        choice,
                        false,
                    )
                    .unwrap();
                    assert_eq!(
                        got.radius_m,
                        scale.unwrap_or(own),
                        "{source} {choice:?} {scale:?}"
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
