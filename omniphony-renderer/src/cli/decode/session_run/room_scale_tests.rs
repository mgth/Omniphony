//! A CLI `--save-config` keeps the room's physical scale: the next start,
//! on whichever layout it resolves, plays the room the saving run played.

use super::*;
use crate::cli::command::{Commands, ParsedCli};
use orender_engine::start_layout::start_layout;
use renderer::config::{Config, RenderConfig};
use renderer::speaker_layout::SpeakerLayout;
use renderer::test_support::TempDir;

/// `[width, length, height, rear, lower]` ratios of a section's room.
fn ratios(render: &RenderConfig) -> [f32; 5] {
    let room = renderer::config_fields::room::resolve(render).unwrap();
    [
        room.ratio[0],
        room.ratio[1],
        room.ratio[2],
        room.rear,
        room.lower,
    ]
}

/// Resolve a `render` run from `argv` the way `cmd_render` does.
fn resolve(argv: &[&str]) -> (ParsedCli, ResolvedRun) {
    let parsed = ParsedCli::parse_from(argv.iter().copied()).expect("parse render args");
    let Commands::Render(args) = &parsed.cli.command else {
        unreachable!("render subcommand")
    };
    let sources = parsed.render_sources();
    let run = resolve_effective_decode_args(args, &parsed.cli, &sources, None).expect("resolved");
    (parsed, run)
}

/// The ratios and radius a run plays: its render section at the layout
/// its start resolves (the `--speaker-layout` flag or the section's link,
/// else the embedded layout, else 7.1.4).
fn played(run: &ResolvedRun) -> ([f32; 5], f32) {
    let radius = start_layout(run.args.speaker_layout.as_deref(), Some(&run.render_cfg))
        .expect("a start plays")
        .0
        .radius_m;
    (ratios(&run.render_cfg), radius)
}

/// The layout sources a section can play on: embedded, the 7.1.4 default,
/// a file it links, a layout file given with `--speaker-layout` to the
/// saving run and the restart, and a layout an embedded host gives at the
/// restart only.
const SOURCES: [&str; 5] = ["embedded", "default", "link", "host flag", "host at start"];

/// The radius of the layout file a section links, and of the host's.
const LINK_RADIUS: f32 = 1.25;
const HOST_RADIUS: f32 = 1.75;

struct Files {
    _dir: TempDir,
    path: std::path::PathBuf,
    link: std::path::PathBuf,
    host: std::path::PathBuf,
    one_metre: SpeakerLayout,
}

fn files(tag: &str) -> Files {
    let dir = TempDir::new(tag);
    let path = dir.join("config.yaml");
    let link = dir.join("five-one.yaml");
    let host = dir.join("seven-one.yaml");
    // Each source at a radius of its own, so a cell that plays the wrong
    // layout or fits one it should not shows.
    let mut one_metre = SpeakerLayout::preset("5.1").unwrap();
    one_metre.radius_m = 1.0;
    let mut linked = SpeakerLayout::preset("5.1").unwrap();
    linked.radius_m = LINK_RADIUS;
    linked.save_to_file(&link).unwrap();
    let mut host_layout = SpeakerLayout::preset("7.1").unwrap();
    host_layout.radius_m = HOST_RADIUS;
    host_layout.save_to_file(&host).unwrap();
    Files {
        _dir: dir,
        path,
        link,
        host,
        one_metre,
    }
}

impl Files {
    /// `room` on `source`, written as the config file.
    fn write(&self, mut room: RenderConfig, source: &str) {
        match source {
            "embedded" => room.current_layout = Some(self.one_metre.clone()),
            "link" => room.speaker_layout = Some(self.link.clone()),
            _ => {}
        }
        room.extra
            .insert("future_key".into(), serde_yaml_ng::Value::from("kept"));
        Config {
            render: Some(room),
            ..Default::default()
        }
        .save(&self.path)
        .unwrap();
    }

    /// `orender --config <path> [--save-config] render [--speaker-layout
    /// <host>] <flags> in.thd`.
    fn argv<'a>(&'a self, save: bool, source: &str, flags: &[&'a str]) -> Vec<String> {
        let mut argv = vec![
            "orender".to_string(),
            "--config".into(),
            self.path.display().to_string(),
        ];
        if save {
            argv.push("--save-config".into());
        }
        argv.push("render".into());
        if source == "host flag" {
            argv.extend(["--speaker-layout".into(), self.host.display().to_string()]);
        }
        argv.extend(flags.iter().map(|flag| flag.to_string()));
        argv.push("in.thd".into());
        argv
    }

    /// Save with `flags` on `source`: the room the saving run played, and
    /// the room and radius each restart plays (the CLI's, and an embedded
    /// host's, which gets the host layout on "host at start").
    fn save_and_restart(&self, source: &str, flags: &[&str]) -> anyhow::Result<Restarts> {
        let argv = self.argv(true, source, flags);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let (parsed, run) = resolve(&argv);
        let sources = parsed.render_sources();
        assert!(maybe_save_effective_config(&parsed.cli, &run, &sources)?);
        let saved = Config::load(&self.path).unwrap().render.unwrap();
        // As written, before a load derives anything from it.
        let written: Config =
            serde_yaml_ng::from_str(&std::fs::read_to_string(&self.path).unwrap()).unwrap();

        let argv = self.argv(false, source, &[]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let (_, restart) = resolve(&argv);
        let host_at_start = (source == "host at start").then_some(self.host.as_path());
        let embedded_radius = start_layout(host_at_start, Some(&saved))
            .expect("an embedded start plays")
            .0
            .radius_m;
        Ok(Restarts {
            run: played(&run),
            cli: played(&restart),
            embedded: (ratios(&saved), embedded_radius),
            saved,
            written: written.render.unwrap(),
        })
    }
}

struct Restarts {
    run: ([f32; 5], f32),
    cli: ([f32; 5], f32),
    embedded: ([f32; 5], f32),
    saved: RenderConfig,
    written: RenderConfig,
}

fn same(a: ([f32; 5], f32), b: ([f32; 5], f32)) -> bool {
    a.0.iter().zip(b.0).all(|(x, y)| (x - y).abs() <= 1e-4) && (a.1 - b.1).abs() <= 1e-4
}

/// An 8 m room stored in metres comes back after a CLI save and a restart
/// as the run played it: the same ratios and the same radius (half the
/// width), so the same render (distances are measured in ratio units) and
/// the same size. Every room flag (none, the three ratios with a width of 1
/// and other than 1, rear, lower) on every layout source, restarted from
/// the command line and by an embedded host.
///
/// A width of 1 goes back to metres; another width stays in ratio keys
/// (metres hold a width of 1) next to the scale the run played at
/// (`room_scale_m`), which every layout a start resolves is fitted to.
#[test]
fn a_cli_save_restarts_on_the_room_the_run_played() {
    let files = files("orender-cli-room-metres");
    // [width, front, height, rear, lower] in metres.
    let file_room = [8.0f32, 10.0, 5.0, 3.0, 1.0];
    let run_radius = file_room[0] / 2.0;
    let flags: [&[&str]; 6] = [
        &[],
        &["--room-ratio", "1,3,1"],
        &["--room-ratio", "2,3,1"],
        &["--room-ratio", "1.5,2,0.75"],
        &["--room-ratio-rear", "0.5"],
        &["--room-ratio-lower", "0.5"],
    ];
    let mut failed = Vec::new();
    let mut cells = 0;
    for flag_args in flags {
        for source in SOURCES {
            cells += 1;
            let cell = format!("{flag_args:?} × {source}");
            files.write(
                RenderConfig {
                    room_width_m: Some(file_room[0]),
                    room_front_m: Some(file_room[1]),
                    room_height_m: Some(file_room[2]),
                    room_rear_m: Some(file_room[3]),
                    room_lower_m: Some(file_room[4]),
                    ..Default::default()
                },
                source,
            );
            let restarts = match files.save_and_restart(source, flag_args) {
                Ok(restarts) => restarts,
                Err(e) => {
                    failed.push(format!("{cell}: save failed: {e:#}"));
                    continue;
                }
            };
            if (restarts.run.1 - run_radius).abs() > 1e-4 {
                failed.push(format!(
                    "{cell}: the saving run plays at {} m, not the file's {run_radius} m",
                    restarts.run.1
                ));
            }
            for (who, restarted) in [("CLI", restarts.cli), ("embedded", restarts.embedded)] {
                if !same(restarted, restarts.run) {
                    failed.push(format!(
                        "{cell}: the {who} restart plays {restarted:?}, the run played {:?}",
                        restarts.run
                    ));
                }
            }
            let saved = &restarts.saved;
            let width_one = (restarts.run.0[0] - 1.0).abs() <= 1e-6;
            if width_one != saved.room_width_m.is_some()
                || width_one == saved.room_scale_m.is_some()
            {
                failed.push(format!(
                    "{cell}: stored as width {:?} m, scale {:?}",
                    saved.room_width_m, saved.room_scale_m
                ));
            }
            let written = &restarts.written;
            if width_one && written.room_ratio.is_some() {
                failed.push(format!(
                    "{cell}: ratio keys {:?} kept next to the metres",
                    written.room_ratio
                ));
            }
            // A layout the save embeds is written at the radius it plays
            // (what a build that does not know the scale key reads).
            if let Some(layout) = written.current_layout.as_ref()
                && (layout.radius_m - run_radius).abs() > 1e-4
            {
                failed.push(format!(
                    "{cell}: the embedded layout is written at {} m",
                    layout.radius_m
                ));
            }
            if saved.extra.get("future_key").is_none() {
                failed.push(format!("{cell}: the unknown key is lost"));
            }
        }
    }
    assert_eq!(cells, 30);
    assert!(failed.is_empty(), "\n{}", failed.join("\n"));
}

/// A room the file already keeps in ratios, through a CLI save and a
/// restart, on every layout source and room flag. With its scale stored
/// (`room_scale_m`) it restarts at that scale: the scale stays next to a
/// width other than 1 and goes into the metres for a width of 1. Without
/// one (a file from before the key) nothing changes: no scale is written,
/// and the layout a start resolves plays at its own radius.
#[test]
fn a_cli_save_keeps_a_room_stored_in_ratios() {
    let files = files("orender-cli-room-ratios");
    let default_radius = SpeakerLayout::preset("7.1.4").unwrap().radius_m;
    // (flags, the width the room has after them)
    let flags: [(&[&str], f32); 4] = [
        (&[], 2.0),
        (&["--room-ratio-rear", "0.5"], 2.0),
        (&["--room-ratio", "1.5,2,0.75"], 1.5),
        (&["--room-ratio", "1,3,1"], 1.0),
    ];
    let mut failed = Vec::new();
    let mut cells = 0;
    for scale in [Some(4.0f32), None] {
        for (flag_args, width) in flags {
            for source in SOURCES {
                cells += 1;
                let cell = format!("{scale:?} × {flag_args:?} × {source}");
                files.write(
                    RenderConfig {
                        room_ratio: Some("2,3,1".into()),
                        room_scale_m: scale,
                        ..Default::default()
                    },
                    source,
                );
                let restarts = files
                    .save_and_restart(source, flag_args)
                    .unwrap_or_else(|e| panic!("{cell}: save failed: {e:#}"));
                let saved = &restarts.saved;
                assert!(
                    (restarts.run.0[0] - width).abs() <= 1e-4,
                    "{cell}: {:?}",
                    restarts.run
                );
                for (who, restarted) in [("CLI", restarts.cli), ("embedded", restarts.embedded)] {
                    // Without a scale, the layout each restart plays at
                    // its own radius: what the save embedded (the file's,
                    // the link's, the flag's), the host's at the start, or
                    // 7.1.4.
                    let expected_radius = match (scale, source, who) {
                        (Some(scale), _, _) => scale,
                        (None, "embedded", _) => 1.0,
                        (None, "link", _) => LINK_RADIUS,
                        (None, "host flag", _) | (None, "host at start", "embedded") => HOST_RADIUS,
                        (None, _, _) => default_radius,
                    };
                    if !same(restarted, (restarts.run.0, expected_radius)) {
                        failed.push(format!(
                            "{cell}: the {who} restart plays {restarted:?}, expected {:?} at {expected_radius} m",
                            restarts.run.0
                        ));
                    }
                }
                let edited_to_width_one = !flag_args.is_empty() && width == 1.0;
                let stored = (saved.room_width_m, saved.room_scale_m);
                let expected = match scale {
                    Some(scale) if edited_to_width_one => (Some(2.0 * scale), None),
                    Some(scale) => (None, Some(scale)),
                    None => (None, None),
                };
                if stored != expected {
                    failed.push(format!(
                        "{cell}: stored (width, scale) {stored:?}, expected {expected:?}"
                    ));
                }
                if saved.extra.get("future_key").is_none() {
                    failed.push(format!("{cell}: the unknown key is lost"));
                }
            }
        }
    }
    assert_eq!(cells, 40);
    assert!(failed.is_empty(), "\n{}", failed.join("\n"));
}

/// A CLI save without a room flag leaves the room as the file stored it:
/// metres that name only some extents keep the others absent, and a room
/// in ratios next to its scale stays so, a width of 1 included.
#[test]
fn a_cli_save_without_a_room_flag_keeps_the_room_as_stored() {
    let files = files("orender-cli-room-as-stored");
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
    for (what, room) in [
        (
            "partial metres",
            RenderConfig {
                room_width_m: Some(8.0),
                room_front_m: Some(10.0),
                ..Default::default()
            },
        ),
        (
            "ratios of width 1 and their scale",
            RenderConfig {
                room_ratio: Some("1,3,1".into()),
                room_scale_m: Some(4.0),
                ..Default::default()
            },
        ),
    ] {
        for source in SOURCES {
            let cell = format!("{what} × {source}");
            files.write(room.clone(), source);
            let restarts = files
                .save_and_restart(source, &["--osc-port", "9124"])
                .unwrap_or_else(|e| panic!("{cell}: save failed: {e:#}"));
            assert_eq!(room_keys(&restarts.written), room_keys(&room), "{cell}");
            assert!(same(restarts.cli, restarts.run), "{cell}");
            assert!((restarts.run.1 - 4.0).abs() <= 1e-4, "{cell}");
        }
    }
}

/// A CLI save writes only finite room lengths, and the restart plays the
/// room the run played, whatever a hand-edited file holds: a width or a
/// scale that is no length (ignored at load, dropped by the save), a width
/// or a scale beyond the ceiling (lowered to it), an extent that is no
/// length, and a ratio key beyond the bound of the room ratios (read at
/// it), saved in metres at up to the largest ratio at the largest scale.
#[test]
fn a_cli_save_never_writes_a_room_that_is_no_length() {
    let files = files("orender-cli-room-no-length");
    let rooms = [
        (
            "infinite width",
            RenderConfig {
                room_width_m: Some(f32::INFINITY),
                room_front_m: Some(10.0),
                ..Default::default()
            },
        ),
        (
            "width not a number",
            RenderConfig {
                room_width_m: Some(f32::NAN),
                ..Default::default()
            },
        ),
        (
            "width beyond the ceiling",
            RenderConfig {
                room_width_m: Some(3.0e38),
                ..Default::default()
            },
        ),
        (
            "infinite front",
            RenderConfig {
                room_width_m: Some(8.0),
                room_front_m: Some(f32::INFINITY),
                ..Default::default()
            },
        ),
        (
            "scale beyond the ceiling",
            RenderConfig {
                room_ratio: Some("2,3,1".into()),
                room_scale_m: Some(1.0e33),
                ..Default::default()
            },
        ),
        (
            "infinite scale",
            RenderConfig {
                room_ratio: Some("2,3,1".into()),
                room_scale_m: Some(f32::INFINITY),
                ..Default::default()
            },
        ),
        (
            "scale of 0",
            RenderConfig {
                room_ratio: Some("2,3,1".into()),
                room_scale_m: Some(0.0),
                ..Default::default()
            },
        ),
        (
            "8 m room",
            RenderConfig {
                room_width_m: Some(8.0),
                ..Default::default()
            },
        ),
        (
            "rear ratio far beyond the bound",
            RenderConfig {
                room_ratio: Some("2,3,1".into()),
                room_ratio_rear: Some(3.0e38),
                room_scale_m: Some(4.0),
                ..Default::default()
            },
        ),
        (
            "rear ratio beyond the bound",
            RenderConfig {
                room_ratio: Some("2,3,1".into()),
                room_ratio_rear: Some(1.0e6),
                room_scale_m: Some(4.0),
                ..Default::default()
            },
        ),
    ];
    let flags: [&[&str]; 4] = [
        &[],
        &["--room-ratio", "1,3,1"],
        &["--room-ratio", "2,3,1"],
        &["--room-ratio", "1,100,1"],
    ];
    let close = |a: f32, b: f32| (a - b).abs() <= 1e-4 * a.abs().max(1.0);
    let mut failed = Vec::new();
    for (what, room) in &rooms {
        for flag_args in flags {
            for source in SOURCES {
                let cell = format!("{what} × {flag_args:?} × {source}");
                files.write(room.clone(), source);
                let restarts = match files.save_and_restart(source, flag_args) {
                    Ok(restarts) => restarts,
                    Err(e) => {
                        failed.push(format!("{cell}: save failed: {e:#}"));
                        continue;
                    }
                };
                let w = &restarts.written;
                let lengths = [
                    w.room_width_m,
                    w.room_front_m,
                    w.room_height_m,
                    w.room_rear_m,
                    w.room_lower_m,
                    w.room_scale_m,
                    w.room_ratio_rear,
                    w.room_ratio_lower,
                ];
                if lengths.iter().flatten().any(|v| !v.is_finite())
                    || w.room_scale_m.is_some_and(|scale| scale <= 0.0)
                {
                    failed.push(format!("{cell}: writes {lengths:?}"));
                }
                for (who, (ratios, radius)) in
                    [("cli", restarts.cli), ("embedded", restarts.embedded)]
                {
                    let (run_ratios, run_radius) = restarts.run;
                    // Without a scale, a host's layout at the start plays
                    // at its own radius.
                    let run_radius = if restarts.saved.room_scale().is_none()
                        && source == "host at start"
                        && who == "embedded"
                    {
                        HOST_RADIUS
                    } else {
                        run_radius
                    };
                    if !radius.is_finite()
                        || ratios.iter().any(|r| !r.is_finite())
                        || !close(radius, run_radius)
                        || !ratios.iter().zip(run_ratios).all(|(a, b)| close(*a, b))
                    {
                        failed.push(format!(
                            "{cell}: {who} plays {ratios:?} at {radius}, the run \
                             {run_ratios:?} at {run_radius}"
                        ));
                    }
                }
            }
        }
    }
    assert!(failed.is_empty(), "\n{}", failed.join("\n"));
}

/// A CLI save writes only a room the run can play. A room ratio that
/// overflows or does not parse fails the save (the renderer would refuse
/// to start on it) and leaves the file as it was, whatever the room flags
/// beside it, unless a `--room-ratio` flag replaces it. A rear, lower or
/// centre blend that is no number, which a load reads as absent, is not
/// written back next to the ratio keys the save keeps.
#[test]
fn a_cli_save_writes_only_a_room_the_run_can_play() {
    let files = files("orender-cli-room-unplayable");
    let unplayable = [
        ("overflowing length", "1,1e39,1"),
        ("overflowing width", "1e39,2,1"),
        ("length that does not parse", "1,abc,1"),
        ("two parts", "1,2"),
    ];
    let mut failed = Vec::new();
    for (what, ratio) in unplayable {
        let room = RenderConfig {
            room_ratio: Some(ratio.into()),
            room_scale_m: Some(4.0),
            ..Default::default()
        };
        let refused: [&[&str]; 4] = [
            &[],
            &["--room-ratio-rear", "2"],
            &["--room-ratio-lower", "0.25"],
            &["--master-gain", "-3"],
        ];
        for flags in refused {
            for source in SOURCES {
                let cell = format!("{what} × {flags:?} × {source}");
                files.write(room.clone(), source);
                let before = std::fs::read_to_string(&files.path).unwrap();
                match files.save_and_restart(source, flags) {
                    Ok(restarts) => failed.push(format!(
                        "{cell}: saved, writes {:?}",
                        restarts.written.room_ratio
                    )),
                    Err(e) if !format!("{e:#}").contains("room") => {
                        failed.push(format!("{cell}: refused without naming the room: {e:#}"))
                    }
                    Err(_) => {}
                }
                if std::fs::read_to_string(&files.path).unwrap() != before {
                    failed.push(format!("{cell}: the file changed"));
                }
            }
        }
        // A room flag that replaces the ratio is a room the run plays.
        for source in SOURCES {
            files.write(room.clone(), source);
            if let Err(e) = files.save_and_restart(source, &["--room-ratio", "2,3,1"]) {
                failed.push(format!("{what} × --room-ratio × {source}: {e:#}"));
            }
        }
    }

    let no_number = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
    for value in no_number {
        let room = RenderConfig {
            room_ratio: Some("2,3,1".into()),
            room_ratio_rear: Some(value),
            room_ratio_lower: Some(value),
            room_ratio_center_blend: Some(value),
            room_scale_m: Some(4.0),
            ..Default::default()
        };
        let flags: [&[&str]; 3] = [&[], &["--room-ratio-rear", "2"], &["--master-gain", "-3"]];
        for flags in flags {
            for source in SOURCES {
                let cell = format!("{value} × {flags:?} × {source}");
                files.write(room.clone(), source);
                let restarts = match files.save_and_restart(source, flags) {
                    Ok(restarts) => restarts,
                    Err(e) => {
                        failed.push(format!("{cell}: save failed: {e:#}"));
                        continue;
                    }
                };
                let w = &restarts.written;
                let kept = [
                    w.room_ratio_rear,
                    w.room_ratio_lower,
                    w.room_ratio_center_blend,
                ];
                if kept.iter().flatten().any(|v| !v.is_finite()) {
                    failed.push(format!("{cell}: writes {kept:?}"));
                }
                if !same(restarts.cli, restarts.run) {
                    failed.push(format!(
                        "{cell}: restarts on {:?}, the run played {:?}",
                        restarts.cli, restarts.run
                    ));
                }
            }
        }
    }
    assert!(failed.is_empty(), "\n{}", failed.join("\n"));
}
