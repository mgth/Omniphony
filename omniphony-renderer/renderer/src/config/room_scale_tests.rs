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
            Some("1.0,3,1"),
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
    crate::config_fields::room::store(&mut rc, [2.0, 3.0, 1.0], 3.0, 0.5);
    assert_eq!(rc.room_scale_m, None);
    assert_eq!(rc.room_width_m, Some(16.0));
    assert_eq!(rc.room_front_m, Some(12.0));
    assert_eq!(rc.room_height_m, Some(4.0));
    assert_eq!(rc.room_ratio, None);
}

/// A room scale is a finite length between the floor and the ceiling, and
/// every room ratio a section is read with is finite and bounded, whatever a
/// hand-edited file holds: a width or a scale that is no length (infinite,
/// not a number) is ignored, one beyond the bounds is brought to them, an
/// extent that is no length falls back to its default, and a ratio beyond
/// the options' bound is lowered to it. So a save cannot write a room that
/// is not finite.
#[test]
fn a_room_scale_is_a_finite_length_within_bounds() {
    let dir = TempDir::new("orender-room-scale-bounds");
    let path = dir.join("config.yaml");
    let ceiling = MAX_ROOM_SCALE_M;
    let max = crate::config_fields::room::MAX_RATIO;
    // (room, scale, [width, length, height, rear, lower] it is read with)
    let default_room = [1.0, 2.0, 1.0, 2.0, 0.5];
    for (room, scale, ratios) in [
        ("  room_width_m: .inf\n", None, default_room),
        ("  room_width_m: -.inf\n", None, default_room),
        ("  room_width_m: .nan\n", None, default_room),
        (
            "  room_width_m: .inf\n  room_scale_m: 2.0\n",
            Some(2.0),
            default_room,
        ),
        (
            "  room_width_m: 3.0e38\n",
            Some(ceiling),
            [1.0, 2.0, 1.0, 1.0, 0.5],
        ),
        (
            "  room_width_m: 8.0\n  room_front_m: .inf\n",
            Some(4.0),
            [1.0, 2.0, 1.0, 1.0, 0.5],
        ),
        (
            "  room_width_m: 8.0\n  room_rear_m: .nan\n",
            Some(4.0),
            [1.0, 2.0, 1.0, 1.0, 0.5],
        ),
        (
            "  room_width_m: 8.0\n  room_lower_m: 3.0e38\n",
            Some(4.0),
            [1.0, 2.0, 1.0, 1.0, max],
        ),
        (
            "  room_width_m: 0.0\n  room_front_m: 3.0e38\n",
            Some(0.01),
            [1.0, max, 1.0, 1.0, 0.5],
        ),
        (
            "  room_ratio: 1,3,1\n  room_scale_m: 1.0e33\n",
            Some(ceiling),
            [1.0, 3.0, 1.0, 3.0, 0.5],
        ),
        (
            "  room_ratio: 1,3,1\n  room_scale_m: .inf\n",
            None,
            [1.0, 3.0, 1.0, 3.0, 0.5],
        ),
        (
            "  room_ratio: 1,3,1\n  room_scale_m: .nan\n",
            None,
            [1.0, 3.0, 1.0, 3.0, 0.5],
        ),
        (
            "  room_ratio: 1,1e30,1\n  room_ratio_rear: 1.0e6\n  \
             room_ratio_lower: .inf\n  room_scale_m: 4.0\n",
            Some(4.0),
            [1.0, max, 1.0, max, 0.5],
        ),
    ] {
        std::fs::write(
            &path,
            format!("render:\n{room}  current_layout:\n    radius_m: 2.5\n    speakers: []\n"),
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        let render = config.render.as_ref().unwrap();
        assert_eq!(render.room_scale(), scale, "{room}");
        let radius = render.current_layout.as_ref().unwrap().radius_m;
        assert_eq!(radius, scale.unwrap_or(2.5), "{room}");
        let resolved = crate::config_fields::room::resolve(render).unwrap();
        let read = [
            resolved.ratio[0],
            resolved.ratio[1],
            resolved.ratio[2],
            resolved.rear,
            resolved.lower,
        ];
        assert!(
            read.iter().zip(ratios).all(|(a, b)| (a - b).abs() <= 1e-4),
            "{room}: read {read:?}, expected {ratios:?}"
        );
        let mut fitted = layout(1.5);
        render.fit_layout_to_room(&mut fitted);
        assert_eq!(fitted.radius_m, scale.unwrap_or(1.5), "{room}");
    }
    // A ratio part under the floor is raised to it, as the geometry and the
    // room options floor it; a centre blend that is no number reads as
    // absent.
    let room =
        crate::config_fields::room::parse("1,0,-2", None, Some(f32::NAN), Some(f32::NAN)).unwrap();
    assert_eq!(room.ratio, [1.0, 0.01, 0.01]);
    assert_eq!(room.rear, 0.01);
    assert_eq!(room.lower, crate::config_fields::room::DEFAULT_LOWER);
    assert_eq!(
        room.center_blend,
        crate::config_fields::room::DEFAULT_CENTER_BLEND
    );
    // A room ratio that is no number is malformed, as text that is none is
    // (a start or a profile switch on it is refused).
    for ratio in ["1,inf,1", "1,-inf,1", "nan,2,1", "1,2,1e39"] {
        assert!(
            crate::config_fields::room::parse(ratio, None, None, None).is_err(),
            "{ratio}"
        );
    }
}

/// The live writers (the Save, a profile created from the live state, the
/// handoff) store the room in metres against the section's layout radius:
/// within the bounds a room scale reads back in, in double precision, so
/// every length is finite and the room reads back as the live state held it.
#[test]
fn the_live_save_writes_finite_lengths_that_read_back() {
    use crate::live_params::LiveParams;
    use crate::options::{OptionEnv, seed_live_from_config, store_live_to_config};
    let env = OptionEnv::detached();
    let max = crate::config_fields::room::MAX_RATIO;
    for (what, mut render, radius) in [
        (
            "ratios beyond the bound at the ceiling scale",
            RenderConfig {
                room_ratio: Some("1,1e30,1".into()),
                room_ratio_rear: Some(1.0e6),
                room_scale_m: Some(1.0e33),
                current_layout: Some(layout(1.0)),
                ..Default::default()
            },
            MAX_ROOM_SCALE_M,
        ),
        (
            "a layout far beyond the ceiling",
            RenderConfig {
                room_ratio: Some("1,100,1".into()),
                current_layout: Some(layout(1.0e33)),
                ..Default::default()
            },
            MAX_ROOM_SCALE_M,
        ),
        (
            "a layout radius that is not a number",
            RenderConfig {
                room_ratio: Some("1,3,1".into()),
                room_ratio_center_blend: Some(f32::NAN),
                current_layout: Some(layout(f32::NAN)),
                ..Default::default()
            },
            1.0,
        ),
        (
            "a layout under the floor",
            RenderConfig {
                room_ratio: Some("1,3,1".into()),
                current_layout: Some(layout(1.0e-9)),
                ..Default::default()
            },
            MIN_ROOM_SCALE_M,
        ),
    ] {
        render.normalize_room_meters();
        let mut live = LiveParams::default();
        seed_live_from_config(&mut live, &render, &env);
        let played = crate::config_fields::room::resolve(&render).unwrap();
        store_live_to_config(&mut render, &live, &env);
        let lengths = [
            render.room_width_m,
            render.room_front_m,
            render.room_height_m,
            render.room_rear_m,
            render.room_lower_m,
            render.room_ratio_center_blend,
        ];
        assert!(
            lengths.iter().all(|m| m.is_some_and(f32::is_finite)),
            "{what}: {lengths:?}"
        );
        let width = played.ratio[0] * 2.0 * radius;
        assert!(
            (render.room_width_m.unwrap() - width).abs() <= 1e-3 * width,
            "{what}: width {:?}, expected {width}",
            render.room_width_m
        );
        let back: RenderConfig =
            serde_yaml_ng::from_str(&serde_yaml_ng::to_string(&render).unwrap()).unwrap();
        let mut back = back;
        back.normalize_room_meters();
        let read = crate::config_fields::room::resolve(&back).unwrap();
        assert!(back.room_scale().is_some_and(f32::is_finite), "{what}");
        let ratios = |room: &crate::config_fields::room::Room| {
            [
                room.ratio[1] / room.ratio[0],
                room.ratio[2] / room.ratio[0],
                room.rear / room.ratio[0],
                room.lower / room.ratio[0],
            ]
        };
        // Metres hold a width of 1, so compare the proportions; each is
        // finite and within the bound.
        for (a, b) in ratios(&read).iter().zip(ratios(&played)) {
            assert!(a.is_finite() && *a <= max, "{what}: {read:?}");
            assert!(
                (a - b).abs() <= 1e-3 * b.max(1.0),
                "{what}: {read:?} vs {played:?}"
            );
        }
    }
}

/// A live Save (and a profile created from the live state, the handoff)
/// stores the room in metres when it reads back as it is, else in ratios
/// next to `room_scale_m`. Every room the room options can set (each ratio
/// within [`MIN_RATIO`, `MAX_RATIO`]) reloads at the size it was saved at,
/// seeds the live state with that room, and saves again to the same file:
/// the width ratio and each extent at either bound, and the two rooms a
/// metre save re-based out of the bounds (0.5,60,1 and 2,3,0.01).
#[test]
fn a_live_save_of_any_room_the_controls_set_reloads_at_its_size() {
    use crate::config_fields::room::{MAX_RATIO, MIN_RATIO, resolve};
    use crate::live_params::LiveParams;
    use crate::options::{OptionEnv, seed_live_from_config, store_live_to_config};
    let env = OptionEnv::detached();
    let dir = TempDir::new("orender-room-rebase");
    let path = dir.join("config.yaml");
    let reload = |render: &RenderConfig| {
        let yaml = serde_yaml_ng::to_string(render).unwrap();
        let section: String = yaml.lines().map(|line| format!("  {line}\n")).collect();
        std::fs::write(&path, format!("render:\n{section}")).unwrap();
        Config::load(&path).unwrap().render.unwrap()
    };
    let room_keys = |render: &RenderConfig| {
        (
            [
                render.room_width_m,
                render.room_front_m,
                render.room_height_m,
                render.room_rear_m,
                render.room_lower_m,
                render.room_ratio_rear,
                render.room_ratio_lower,
                render.room_scale_m,
            ],
            render.room_ratio.clone(),
        )
    };
    // Metres are rounded to the micrometre: within that, or 1e-5 of the
    // value.
    let close_m = |a: f32, b: f32| (a - b).abs() <= 1e-5 * b.abs() + 1e-6;
    // Ratios read from a reload, compared at its scale.
    let close = |a: f32, b: f32| (a - b).abs() <= 1e-5 * b.abs().max(1e-3);
    // [length, height, rear, lower]
    let extents = [
        [MAX_RATIO, MIN_RATIO, MAX_RATIO, MIN_RATIO],
        [MIN_RATIO, MAX_RATIO, MIN_RATIO, MAX_RATIO],
        [60.0, 1.0, 60.0, 0.5],
        [3.0, 0.01, 3.0, 0.5],
        [2.0, 1.0, 2.0, 0.5],
        [1.0 / 3.0, 0.01234, 1.0 / 3.0, 0.01234],
    ];
    let mut in_ratios = 0;
    // The layout radius, or `None` for a section that embeds no layout (it
    // plays on a link or the host's, fitted to the room saved before: 7 m
    // wide, a scale of 3.5).
    let layouts = [
        Some(MIN_ROOM_SCALE_M),
        Some(1.0),
        Some(10.0),
        Some(MAX_ROOM_SCALE_M),
        None,
    ];
    for embedded in layouts {
        let radius = embedded.unwrap_or(3.5);
        for width in [MIN_RATIO, 0.5, 1.0, 2.0, MAX_RATIO] {
            for [length, height, rear, lower] in extents {
                let what = format!(
                    "radius {radius}, room {width},{length},{height}, rear {rear}, lower {lower}"
                );
                // A room saved before, in both forms at once: the save
                // replaces every key.
                let mut render = RenderConfig {
                    room_width_m: Some(7.0),
                    room_front_m: Some(9.0),
                    room_height_m: Some(3.0),
                    room_rear_m: Some(4.0),
                    room_lower_m: Some(1.0),
                    room_ratio: Some("3,3,3".into()),
                    room_ratio_rear: Some(3.0),
                    room_ratio_lower: Some(3.0),
                    room_scale_m: Some(5.0),
                    current_layout: embedded.map(layout),
                    ..Default::default()
                };
                let live = LiveParams {
                    room_ratio: [width, length, height],
                    room_ratio_rear: rear,
                    room_ratio_lower: lower,
                    ..Default::default()
                };
                store_live_to_config(&mut render, &live, &env);
                in_ratios += usize::from(render.room_ratio.is_some());
                // One form, nothing left of the other.
                let metres = [
                    render.room_width_m,
                    render.room_front_m,
                    render.room_height_m,
                    render.room_rear_m,
                    render.room_lower_m,
                ];
                let ratios = [
                    render.room_ratio_rear,
                    render.room_ratio_lower,
                    render.room_scale_m,
                ];
                let (kept, dropped) = if render.room_ratio.is_some() {
                    (ratios.to_vec(), metres.to_vec())
                } else {
                    (metres.to_vec(), ratios.to_vec())
                };
                assert!(
                    kept.iter().all(Option::is_some) && dropped.iter().all(Option::is_none),
                    "{what}: metres {metres:?}, ratios {:?} {ratios:?}",
                    render.room_ratio
                );
                let mut back = reload(&render);
                let scale = back.room_scale().unwrap();
                let room = resolve(&back).unwrap();
                let played = [
                    room.ratio[0] * 2.0 * scale,
                    room.ratio[1] * scale,
                    room.ratio[2] * scale,
                    room.rear * scale,
                    room.lower * scale,
                ];
                let saved = [
                    width * 2.0 * radius,
                    length * radius,
                    height * radius,
                    rear * radius,
                    lower * radius,
                ];
                assert!(
                    played.iter().zip(saved).all(|(&a, b)| close_m(a, b)),
                    "{what}: reloads at {played:?}, saved at {saved:?}"
                );
                // The live state seeds with that room (the options clamp a
                // seed to their bounds), and a second save writes it back.
                let mut seeded = LiveParams::default();
                seed_live_from_config(&mut seeded, &back, &env);
                let seeded_room = [
                    seeded.room_ratio[0],
                    seeded.room_ratio[1],
                    seeded.room_ratio[2],
                    seeded.room_ratio_rear,
                    seeded.room_ratio_lower,
                ];
                let read = [
                    room.ratio[0],
                    room.ratio[1],
                    room.ratio[2],
                    room.rear,
                    room.lower,
                ];
                assert!(
                    seeded_room.iter().zip(read).all(|(&a, b)| close(a, b)),
                    "{what}: seeds {seeded_room:?}, plays {read:?}"
                );
                let first = room_keys(&render);
                store_live_to_config(&mut back, &seeded, &env);
                let (again, again_ratio) = room_keys(&back);
                assert_eq!(again_ratio, first.1, "{what}: a second save");
                assert!(
                    again.iter().zip(first.0).all(|(a, b)| match (a, b) {
                        (Some(a), Some(b)) => close(*a, b),
                        (a, b) => a.is_none() && b.is_none(),
                    }),
                    "{what}: a second save writes {again:?}, the first {:?}",
                    first.0
                );
            }
        }
    }
    // Both forms are exercised.
    assert!(in_ratios > 0 && in_ratios < layouts.len() * 5 * extents.len());
}

/// The room writer brings what it is given within the options' bounds, one
/// value that is no number falling back to its default, so either form it
/// writes reads back (a ratio key that is no number would make the config
/// malformed).
#[test]
fn the_room_writer_stores_only_a_room_that_reads_back() {
    use crate::config_fields::room::{MAX_RATIO, MIN_RATIO, resolve, store};
    for (ratio, rear, lower) in [
        ([f32::NAN, 60.0, 1.0], 60.0, 0.5),
        ([0.5, f32::INFINITY, 1.0], f32::NAN, 0.5),
        ([0.5, 60.0, -f32::INFINITY], 60.0, f32::NAN),
        ([1.0e9, 1.0e-9, 1.0], 1.0e9, 1.0e-9),
    ] {
        let mut render = RenderConfig {
            current_layout: Some(layout(1.0)),
            ..Default::default()
        };
        store(&mut render, ratio, rear, lower);
        let lengths = [
            render.room_width_m,
            render.room_front_m,
            render.room_height_m,
            render.room_rear_m,
            render.room_lower_m,
        ];
        assert!(
            lengths.iter().flatten().all(|m| m.is_finite()),
            "{ratio:?}: {lengths:?}"
        );
        let room = resolve(&render).unwrap_or_else(|err| panic!("{ratio:?}: {err}"));
        let read = [
            room.ratio[0],
            room.ratio[1],
            room.ratio[2],
            room.rear,
            room.lower,
        ];
        assert!(
            read.iter()
                .all(|r| r.is_finite() && *r >= MIN_RATIO && *r <= MAX_RATIO * MAX_RATIO),
            "{ratio:?}: {read:?}"
        );
    }
}
