//! The room scale (`render.room_scale_m`, and half the width of a room in
//! metres): how a section reads it, fits a layout to it and writes it back.

use super::*;
use crate::speaker_layout::SpeakerLayout;
use crate::test_support::TempDir;

fn layout(radius_m: f32) -> SpeakerLayout {
    SpeakerLayout {
        radius_m,
        speakers: vec![],
    }
}

/// A room kept in ratios with a scale of its own: the ratios stay, the
/// embedded layout and any layout fitted to the section get the scale.
/// Next to a room in metres the scale is ignored (the width is the scale);
/// a scale that is no length is ignored too.
#[test]
fn room_scale_of_its_own_fits_the_layout_and_keeps_the_ratios() {
    let mut rc = RenderConfig {
        room_ratio: Some("2,3,1".to_string()),
        room_ratio_rear: Some(1.5),
        room_scale_m: Some(4.0),
        current_layout: Some(layout(1.0)),
        ..Default::default()
    };
    rc.normalize_room_meters();
    assert_eq!(rc.room_scale(), Some(4.0));
    assert_eq!(rc.current_layout.as_ref().unwrap().radius_m, 4.0);
    assert_eq!(rc.room_ratio.as_deref(), Some("2,3,1"));
    assert_eq!(rc.room_ratio_rear, Some(1.5));
    assert_eq!(rc.room_ratio_lower, None);
    let mut other = layout(1.0);
    rc.fit_layout_to_room(&mut other);
    assert_eq!(other.radius_m, 4.0);

    // Metres win: the width is the scale.
    rc.room_width_m = Some(6.0);
    assert_eq!(rc.room_scale(), Some(3.0));
    rc.fit_layout_to_room(&mut other);
    assert_eq!(other.radius_m, 3.0);

    for not_a_length in [0.0, -2.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let rc = RenderConfig {
            room_scale_m: Some(not_a_length),
            ..Default::default()
        };
        assert_eq!(rc.room_scale(), None, "{not_a_length}");
        let mut kept = layout(1.5);
        rc.fit_layout_to_room(&mut kept);
        assert_eq!(kept.radius_m, 1.5, "{not_a_length}");
    }
    // A scale below the floor is raised to it, as half a tiny width is.
    let tiny = RenderConfig {
        room_scale_m: Some(1e-6),
        ..Default::default()
    };
    assert_eq!(tiny.room_scale(), Some(0.01));
}

/// A room in metres fits any layout the section plays on, not only the one
/// it embeds: half the width.
#[test]
fn a_room_in_metres_fits_a_layout_the_section_does_not_embed() {
    let rc = RenderConfig {
        room_width_m: Some(8.0),
        room_front_m: Some(12.0),
        ..Default::default()
    };
    assert_eq!(rc.room_scale(), Some(4.0));
    let mut preset = SpeakerLayout::preset("7.1.4").unwrap();
    rc.fit_layout_to_room(&mut preset);
    assert_eq!(preset.radius_m, 4.0);
}

/// A config written before `room_scale_m` existed loads as it did: a room
/// in ratios leaves every layout at its own radius, a room in metres gives
/// half its width, and neither grows a scale key when written back.
#[test]
fn a_config_without_a_room_scale_loads_as_before() {
    let dir = TempDir::new("orender-room-scale-old");
    let path = dir.join("config.yaml");
    let embedded = "  current_layout:\n    radius_m: 2.5\n    speakers: []\n";
    for (room, ratio, rear, lower, radius) in [
        (
            "  room_ratio: 2,3,1\n  room_ratio_rear: 1.5\n",
            Some("2,3,1"),
            Some(1.5),
            None,
            2.5,
        ),
        (
            "  room_width_m: 8.0\n  room_front_m: 12.0\n",
            Some("1.0,3.000000,1.000000"),
            Some(1.0),
            Some(0.5),
            4.0,
        ),
        ("", None, None, None, 2.5),
    ] {
        std::fs::write(
            &path,
            format!("render:\n  future_key: kept\n{room}{embedded}"),
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        let render = config.render.as_ref().unwrap();
        assert_eq!(render.room_scale_m, None, "{room}");
        assert_eq!(render.room_ratio.as_deref(), ratio, "{room}");
        assert_eq!(render.room_ratio_rear, rear, "{room}");
        assert_eq!(render.room_ratio_lower, lower, "{room}");
        assert_eq!(
            render.current_layout.as_ref().unwrap().radius_m,
            radius,
            "{room}"
        );
        // A layout the section does not embed keeps its own radius unless
        // the room is in metres.
        let mut other = layout(1.25);
        render.fit_layout_to_room(&mut other);
        let expected = if room.contains("room_width_m") {
            4.0
        } else {
            1.25
        };
        assert_eq!(other.radius_m, expected, "{room}");
        let back = config.to_yaml().unwrap();
        assert!(!back.contains("room_scale_m"), "{back}");
        assert!(back.contains("future_key: kept"), "{back}");
    }
}

/// The stored scale and the unknown keys next to it survive a load and a
/// write, at the top level and inside a profile; a switch to that profile
/// gives its embedded layout the scale.
#[test]
fn a_room_scale_round_trips_with_unknown_keys() {
    let yaml = "render:\n  room_ratio: 2,3,1\n  room_scale_m: 4.0\n  future_key: kept\n\
                profiles:\n  b:\n    room_ratio: 1.5,2,1\n    room_scale_m: 2.5\n    \
                other_future_key: 7\n    current_layout:\n      radius_m: 1.0\n      \
                speakers: []\n";
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    let mut back: Config = serde_yaml_ng::from_str(&config.to_yaml().unwrap()).unwrap();
    let render = back.render.as_ref().unwrap();
    assert_eq!(render.room_scale_m, Some(4.0));
    assert_eq!(render.room_ratio.as_deref(), Some("2,3,1"));
    assert_eq!(render.extra.len(), 1);
    let b = back.profiles.get("b").unwrap();
    assert_eq!(b.room_scale_m, Some(2.5));
    assert_eq!(b.extra.len(), 1);
    back.switch_profile("b").unwrap();
    let render = back.render.as_ref().unwrap();
    assert_eq!(render.room_scale_m, Some(2.5));
    assert_eq!(render.current_layout.as_ref().unwrap().radius_m, 2.5);
}

/// A room stored in metres replaces the scale key: the width is the scale
/// from then on (the Save stores the room that way).
#[test]
fn storing_the_room_in_metres_drops_the_scale_key() {
    let mut rc = RenderConfig {
        room_ratio: Some("2,3,1".to_string()),
        room_scale_m: Some(4.0),
        current_layout: Some(layout(4.0)),
        ..Default::default()
    };
    crate::config_fields::room::store_ratio(&mut rc, [2.0, 3.0, 1.0]);
    assert_eq!(rc.room_scale_m, None);
    assert_eq!(rc.room_width_m, Some(16.0));
    assert_eq!(rc.room_front_m, Some(12.0));
    assert_eq!(rc.room_height_m, Some(4.0));
    assert_eq!(rc.room_ratio, None);
}
