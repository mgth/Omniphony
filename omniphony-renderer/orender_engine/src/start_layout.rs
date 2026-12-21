//! The speaker layout an engine starts on, fitted to the room the config
//! stores.

use anyhow::Result;
use renderer::config::RenderConfig;
use renderer::live_params::SubstituteLayout;
use renderer::speaker_layout::SpeakerLayout;
use std::path::Path;

/// The layout a start plays: the host's explicit file, else the section's
/// own ([`crate::degraded::section_start_layout`]: the layout it embeds,
/// else its link, else the 7.1.4 preset); whichever it is, at the radius the
/// section's room stores ([`fit_to_room`]). An explicit file that does not
/// load is an error. With it, the stand-in mark of a section's link that did
/// not load (`SubstituteLayout`), which no Save writes in its place.
pub fn start_layout(
    explicit: Option<&Path>,
    render_cfg: Option<&RenderConfig>,
) -> Result<(SpeakerLayout, Option<SubstituteLayout>)> {
    let (layout, substitute) = match explicit {
        Some(path) => (SpeakerLayout::from_file(path)?, None),
        None => crate::degraded::section_start_layout(render_cfg)?,
    };
    Ok((fit_to_room(layout, render_cfg), substitute))
}

/// `layout` at the room scale `render_cfg` stores
/// ([`RenderConfig::fit_layout_to_room`]): half the width of a room in
/// metres, or `room_scale_m` next to a room in ratios. Unchanged when the
/// section stores neither, or there is no section.
pub fn fit_to_room(mut layout: SpeakerLayout, render_cfg: Option<&RenderConfig>) -> SpeakerLayout {
    if let Some(render_cfg) = render_cfg {
        render_cfg.fit_layout_to_room(&mut layout);
    }
    layout
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::degraded::{NoBridgeRuntime, NoBridgeSetup};
    use renderer::test_support::TempDir;

    /// The rooms a section can store: in metres (8 m wide, the scale is
    /// half the width), in ratios next to a scale of their own, and in
    /// ratios alone (a file from before the key), with the radius a start
    /// plays each at (`None`: the layout's own).
    fn rooms() -> [(&'static str, RenderConfig, Option<f32>); 3] {
        [
            (
                "metres",
                RenderConfig {
                    room_width_m: Some(8.0),
                    room_front_m: Some(12.0),
                    ..Default::default()
                },
                Some(4.0),
            ),
            (
                "ratios and scale",
                RenderConfig {
                    room_ratio: Some("2,3,1".into()),
                    room_scale_m: Some(4.0),
                    ..Default::default()
                },
                Some(4.0),
            ),
            (
                "ratios alone",
                RenderConfig {
                    room_ratio: Some("2,3,1".into()),
                    ..Default::default()
                },
                None,
            ),
        ]
    }

    /// Every layout a start can resolve (the host's file, the one the
    /// section embeds or links, the implicit 7.1.4, also in place of a link
    /// that does not load) plays at the scale the section's room stores, on
    /// an engine start and on the decoder-less runtime; a room without a
    /// scale leaves each at its own radius, as before.
    #[test]
    fn every_start_layout_plays_at_the_stored_room_scale() {
        let dir = TempDir::new("orender-start-layout-room");
        let host = dir.join("host.yaml");
        let mut host_layout = SpeakerLayout::preset("7.1").unwrap();
        host_layout.radius_m = 1.5;
        host_layout.save_to_file(&host).unwrap();
        let mut embedded = SpeakerLayout::preset("5.1").unwrap();
        embedded.radius_m = 2.5;
        let link = dir.join("link.yaml");
        let mut linked = SpeakerLayout::preset("9.1.6").unwrap();
        linked.radius_m = 3.5;
        linked.save_to_file(&link).unwrap();
        let implicit_radius = SpeakerLayout::preset("7.1.4").unwrap().radius_m;
        let mut cells = 0;
        for (room, section, scale) in rooms() {
            for (source, explicit, own_radius) in [
                ("host", Some(host.as_path()), 1.5),
                ("embedded", None, 2.5),
                ("implicit", None, implicit_radius),
                ("link", None, 3.5),
                ("missing link", None, implicit_radius),
            ] {
                cells += 1;
                let cell = format!("{room} × {source}");
                let mut render = section.clone();
                match source {
                    "embedded" => render.current_layout = Some(embedded.clone()),
                    "link" => render.speaker_layout = Some(link.clone()),
                    "missing link" => render.speaker_layout = Some(dir.join("missing.yaml")),
                    _ => {}
                }
                // As `Config::load` hands it over.
                render.normalize_room_meters();
                let expected = scale.unwrap_or(own_radius);
                let (started, substitute) = start_layout(explicit, Some(&render)).expect("a start");
                assert_eq!(started.radius_m, expected, "{cell}: engine start");
                // The 7.1.4 shown for a link that does not load stands in
                // for it, at the room's scale all the same.
                let stand_in = source == "missing link";
                assert_eq!(substitute.is_some(), stand_in, "{cell}: engine start");

                let runtime = NoBridgeRuntime::build(NoBridgeSetup::embedded(
                    None,
                    Some(renderer::config::Config {
                        render: Some(render.clone()),
                        ..Default::default()
                    }),
                    false,
                    explicit.map(Path::to_path_buf),
                    Vec::new(),
                    48_000,
                    "no bridge".to_string(),
                    None,
                ))
                .expect("no-bridge runtime");
                assert_eq!(
                    runtime.control().editable_layout().radius_m,
                    expected,
                    "{cell}: decoder-less runtime"
                );
                assert_eq!(
                    runtime.control().layout_substitute().is_some(),
                    stand_in,
                    "{cell}: decoder-less runtime"
                );
            }
        }
        assert_eq!(cells, 15);
        // No section: the layout's own radius.
        assert_eq!(
            start_layout(Some(&host), None).unwrap().0.radius_m,
            1.5,
            "no section"
        );
    }
}
