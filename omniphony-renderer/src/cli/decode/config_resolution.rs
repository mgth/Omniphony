use crate::cli::command::{
    Cli, LogFormat, LogLevel, OutputBackend, OutputFileFormatArg, RenderArgSources, RenderArgs,
};
use anyhow::Result;
use orender_engine::osc_settings::{OscOverrides, OscSettings};
use orender_engine::renderer_build::DEFAULT_ROOM_RATIO;

/// Parse the persisted `output_file_format` string into the CLI enum.
fn parse_output_file_format(s: &str) -> Option<OutputFileFormatArg> {
    match s.trim().to_ascii_lowercase().as_str() {
        "caf" => Some(OutputFileFormatArg::Caf),
        "raw_f32" | "rawf32" | "raw" | "f32" => Some(OutputFileFormatArg::RawF32),
        _ => None,
    }
}

/// String form of [`OutputFileFormatArg`] for persistence.
fn output_file_format_str(fmt: OutputFileFormatArg) -> &'static str {
    match fmt {
        OutputFileFormatArg::RawF32 => "raw_f32",
        OutputFileFormatArg::Caf => "caf",
    }
}

/// Apply the override-only render args onto a `RenderConfig`: the backend
/// parameters and the size-to-spread policy, which are not registry options
/// (the registered options' flags are folded by
/// [`crate::cli::options::store_given_values`]). Each arg is `Option`: `Some`
/// overrides, `None` keeps whatever the on-disk config already set. Shared by
/// the save path (`effective_to_config`) and the run.
pub(super) fn apply_render_cfg_overrides(
    render: &mut renderer::config::RenderConfig,
    args: &RenderArgs,
) {
    if let Some(localize) = args.barycenter_localize {
        render.barycenter_localize = Some(localize);
    }
    if let Some(v) = args.experimental_distance_distance_floor {
        render.experimental_distance_distance_floor = Some(v);
    }
    if let Some(v) = args.experimental_distance_min_active_speakers {
        render.experimental_distance_min_active_speakers = Some(v);
    }
    if let Some(v) = args.experimental_distance_max_active_speakers {
        render.experimental_distance_max_active_speakers = Some(v);
    }
    if let Some(v) = args.experimental_distance_position_error_floor {
        render.experimental_distance_position_error_floor = Some(v);
    }
    if let Some(v) = args.experimental_distance_position_error_nearest_scale {
        render.experimental_distance_position_error_nearest_scale = Some(v);
    }
    if let Some(v) = args.experimental_distance_position_error_span_scale {
        render.experimental_distance_position_error_span_scale = Some(v);
    }
    if let Some(mode) = args.size_to_spread_mode {
        render.size_to_spread_mode = Some(mode.into());
    }
}

/// The gain table file flags. They go into a render section before the settings
/// of the file do: the other flags win over those.
pub(super) fn table_flags(args: &RenderArgs) -> renderer::gain_tables::file_config::TableKeys {
    renderer::gain_tables::file_config::TableKeys {
        table: args.vbap_table.clone(),
        config: args.vbap_table_config.then_some(true),
    }
}

/// Write the renderer flags given explicitly on the command line that are not
/// registry options (the VBAP spread keys, the master gain in dB) into a
/// render config, over whatever the file says.
///
/// The renderer is built from the result by
/// [`orender_engine::renderer_build::build_spatial_renderer`], which the
/// embedded engine runs too (both go through `Engine`), so a config key one host
/// honours cannot be missed by the other, nor defaulted differently. Only explicit flags are written: a flag
/// left at its clap default must not mask the file. Values go to the raw
/// fields (never through the skip-if-default `store`), so an explicit default
/// still overrides a non-default file value, and the legacy VBAP spread keys
/// are then migrated into the `vbap` param bag by the config seed like any
/// old config's — last, so they win over a bag entry from the file.
///
/// Shared by the run and by `--save-config`.
pub(super) fn apply_explicit_renderer_args(
    render: &mut renderer::config::RenderConfig,
    args: &RenderArgs,
    sources: &RenderArgSources<'_>,
) {
    let explicit = |id: &str| sources.is_explicit(id);
    if explicit("spread_from_distance") {
        render.spread_from_distance = Some(true);
    } else if explicit("no_spread_from_distance") {
        render.spread_from_distance = Some(false);
    }
    if explicit("spread_distance_range") {
        render.spread_distance_range = Some(args.spread_distance_range);
    }
    if explicit("spread_distance_curve") {
        render.spread_distance_curve = Some(args.spread_distance_curve);
    }
    if explicit("vbap_spread_min") {
        render.vbap_spread_min = Some(args.vbap_spread_min);
    }
    if explicit("vbap_spread_max") {
        render.vbap_spread_max = Some(args.vbap_spread_max);
    }
    if explicit("master_gain") {
        render.master_gain = Some(args.master_gain);
    }
}

/// The host overrides the OSC flags given on the command line express.
fn osc_overrides(args: &RenderArgs, sources: &RenderArgSources<'_>) -> OscOverrides {
    let explicit = |id: &str| sources.is_explicit(id);
    let pair = |on: &str, off: &str| {
        if explicit(on) {
            Some(true)
        } else if explicit(off) {
            Some(false)
        } else {
            None
        }
    };
    OscOverrides {
        enabled: pair("osc", "no_osc"),
        host: explicit("osc_host").then(|| args.osc_host.clone()),
        port_out: explicit("osc_port").then_some(args.osc_port),
        port_in: explicit("osc_rx_port").then_some(args.osc_rx_port),
        metering: pair("osc_metering", "no_osc_metering"),
        bind: explicit("osc_bind").then(|| args.osc_bind.clone()),
    }
}

/// Resolve the OSC settings through the resolution shared with the embedded
/// engine ([`OscSettings::resolve`]: flag → config → `OMNIPHONY_OSC_PORT` →
/// default). Unlike the embedded engine, the CLI keeps OSC off when no config
/// file exists: see the `osc_settings` module documentation.
pub(super) fn resolve_osc_settings(
    cfg: Option<&renderer::config::RenderConfig>,
    args: &RenderArgs,
    sources: &RenderArgSources<'_>,
) -> OscSettings {
    OscSettings::resolve(cfg, &osc_overrides(args, sources), false)
}

/// Fold resolved OSC settings into the args the rest of the CLI reads.
pub(super) fn apply_osc_settings(args: &mut RenderArgs, osc: OscSettings) {
    args.osc = osc.enabled;
    args.osc_host = osc.host;
    args.osc_port = osc.port_out;
    args.osc_rx_port = osc.port_in;
    args.osc_metering = osc.metering;
    args.osc_bind = osc.bind.to_string();
}

pub(super) fn merge_render_config(
    cfg: &renderer::config::RenderConfig,
    args: &mut RenderArgs,
    arg_sources: &RenderArgSources<'_>,
) {
    use std::str::FromStr;

    // --- Option fields: fill only when None ---
    if args.speaker_layout.is_none() {
        args.speaker_layout = cfg.speaker_layout.clone();
    }
    // The registered options' flags are already folded into `cfg`, so the
    // fields below that mirror them are read from it unconditionally.
    args.output_sample_rate = cfg.output_sample_rate;
    if args.bridge_paths.is_empty() {
        args.bridge_paths = cfg.bridges();
    }
    // In continuous (studio bridge) mode the config is the source of truth for the
    // input pipe, overriding the positional default the studio passes at launch.
    if args.continuous {
        if let Some(ref input_pipe) = cfg.input_pipe {
            args.input = Some(input_pipe.clone());
        }
    }
    // Note: drc_mode currently doesn't have a CLI arg, it's OSC/config only.
    // --- Fields with defaults: apply config only when value equals the clap default ---
    // (If the user explicitly passes the default value, config is ignored — acceptable edge case.)
    if let Some(ref s) = cfg.output_backend {
        match OutputBackend::from_str(s) {
            Ok(backend) => args.output_backend = Some(backend),
            Err(err) => log::warn!("{err}; using the platform default"),
        }
    }
    if let Some(ref s) = cfg.output_file {
        args.output_file = s.clone();
    }
    if let Some(ref s) = cfg.output_file_format {
        match parse_output_file_format(s) {
            Some(fmt) => args.output_file_format = fmt,
            None => log::warn!("Unknown output file format `{s}`; writing raw_f32"),
        }
    }
    if !arg_sources.is_explicit("presentation") {
        if let Some(p) = renderer::config_fields::presentation::get(cfg) {
            args.presentation = p.to_string();
        }
    }
    if !arg_sources.is_explicit("vbap_spread") {
        if let Some(v) = renderer::config_fields::vbap_spread::get(cfg) {
            args.vbap_spread = v;
        }
    }

    // Platform-specific Option fields
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        args.latency_target_ms = cfg.latency_target;
        args.output_device = cfg.output_device.clone();
    }

    // --- Bool fields: CLI enable/disable flags override config; absent → use config ---
    // enable_vbap
    if !arg_sources.is_explicit("enable_vbap") && !arg_sources.is_explicit("disable_vbap") {
        args.enable_vbap = renderer::config_fields::enable_vbap::get(cfg)
            .unwrap_or(renderer::config_fields::enable_vbap::DEFAULT);
    } else if args.disable_vbap {
        args.enable_vbap = false;
    }
    // continuous
    if !arg_sources.is_explicit("continuous") && !arg_sources.is_explicit("no_continuous") {
        args.continuous = renderer::config_fields::continuous::get(cfg)
            .unwrap_or(renderer::config_fields::continuous::DEFAULT);
    } else if args.no_continuous {
        args.continuous = false;
    }
    // bed_conform
    if !arg_sources.is_explicit("bed_conform") && !arg_sources.is_explicit("no_bed_conform") {
        args.bed_conform = renderer::config_fields::bed_conform::get(cfg)
            .unwrap_or(renderer::config_fields::bed_conform::DEFAULT);
    } else if args.no_bed_conform {
        args.bed_conform = false;
    }
}

pub(super) fn effective_to_config(
    args: &RenderArgs,
    sources: &RenderArgSources<'_>,
    cli: &Cli,
    existing: Option<&renderer::config::Config>,
) -> Result<renderer::config::Config> {
    use renderer::config::{Config, GlobalConfig};
    use renderer::speaker_layout::SpeakerLayout;

    let existing_render_cfg = existing.and_then(|c| c.render.as_ref());

    let global = GlobalConfig {
        loglevel: if cli.loglevel != LogLevel::default() {
            Some(format!("{:?}", cli.loglevel).to_lowercase())
        } else {
            None
        },
        log_format: if cli.log_format != LogFormat::default() {
            Some(format!("{:?}", cli.log_format).to_lowercase())
        } else {
            None
        },
        extra: Default::default(),
    };

    // Start from the existing config so every field the CLI cannot express
    // (live_input, embedded current_layout, DRC, monitoring cadences, any
    // unknown `extra` keys) is preserved verbatim instead of being erased.
    let mut render = existing_render_cfg.cloned().unwrap_or_default();

    render.input_pipe = if args.continuous {
        args.input.clone()
    } else {
        None
    };
    renderer::config_fields::presentation::store(&mut render, &args.presentation);
    render.set_bridges(&args.bridge_paths);
    renderer::config_fields::enable_vbap::store(&mut render, args.enable_vbap);
    // Persist the embedded layout instead of a path link. Only override when a
    // layout path is supplied on the CLI; otherwise keep the config's existing
    // embedded `current_layout` (Studio-saved) intact. Before the options
    // below: the room is stored in metres against this layout's radius.
    if let Some(ref layout_path) = args.speaker_layout {
        render.current_layout = Some(SpeakerLayout::from_file(layout_path)?);
        render.speaker_layout = None;
    }
    table_flags(args).put_over(&mut render);
    renderer::config_fields::vbap_spread::store(&mut render, args.vbap_spread);
    // The layout written plays at the scale the file's room stores (half
    // its width in metres, or its `room_scale_m`), as the run played it: a
    // layout file given as a flag, or a link embedded, included, whether or
    // not a room flag replaces the room below.
    if let Some(mut layout) = render.current_layout.take() {
        render.fit_layout_to_room(&mut layout);
        render.current_layout = Some(layout);
    }
    // The room was loaded as ratios (metres are derived into them at load).
    // Without a room flag the file's room stays as stored (in metres, or in
    // ratios next to their scale): the only place its scale is kept for a
    // layout the section does not embed. A room flag is pinned as ratio
    // keys, which metres would override at the next load: the room so
    // edited is stored back at the scale the file's room had, in metres
    // when they can hold it and in ratios next to that scale otherwise
    // (below). A file that stores no scale keeps its room in ratios alone:
    // its scale is the radius of the layout it plays on, as before.
    let file_scale = render.room_scale();
    // A room length the file holds that is no length (infinite, not a
    // number) was ignored at load: it is not written back.
    let length = |metres: Option<f32>| metres.filter(|metres| metres.is_finite());
    let room_in_metres = (
        length(render.room_width_m.take()),
        length(render.room_front_m.take()),
        length(render.room_rear_m.take()),
        length(render.room_height_m.take()),
        length(render.room_lower_m.take()),
    );
    render.room_scale_m = render
        .room_scale_m
        .filter(|scale| scale.is_finite() && *scale > 0.0);
    let given = sources.option_values();
    let room_flag = given
        .iter()
        .any(|(key, _)| matches!(*key, "room_ratio" | "room_ratio_rear" | "room_ratio_lower"));
    // The registered options given as flags, through their rows.
    crate::cli::options::store_given_values(&mut render, &given)?;
    // The other renderer flags over the file's values — the same effective
    // config the run builds its renderer from.
    apply_explicit_renderer_args(&mut render, args, sources);
    // The room the run plays. One the renderer refuses to start on (a ratio
    // that overflows or does not parse) is not saved, whichever flags came
    // with it: only a `--room-ratio` that replaces it makes it playable.
    let played_room = renderer::config_fields::room::resolve(&render).map_err(|e| {
        anyhow::anyhow!("config not saved: the room is not one the renderer can play: {e}")
    })?;
    // A rear, lower or centre blend that is no number reads as absent: it
    // is not written back.
    for value in [
        &mut render.room_ratio_rear,
        &mut render.room_ratio_lower,
        &mut render.room_ratio_center_blend,
    ] {
        *value = value.filter(|value| value.is_finite());
    }
    if !room_flag {
        if room_in_metres.0.is_some() {
            // As stored: the ratio keys were derived from these metres at
            // load, and the metres win over them at the next one.
            render.room_ratio = None;
            render.room_ratio_rear = None;
            render.room_ratio_lower = None;
        }
        (
            render.room_width_m,
            render.room_front_m,
            render.room_rear_m,
            render.room_height_m,
            render.room_lower_m,
        ) = room_in_metres;
    } else if let Some(scale) = file_scale {
        // Bounded ratios at a bounded scale: finite lengths.
        let metres = |ratio: f32| Some(renderer::config_fields::room::metres(ratio, scale));
        let room = played_room;
        if (room.ratio[0] - 1.0).abs() <= 1e-6 {
            render.room_width_m = metres(room.ratio[0] * 2.0);
            render.room_front_m = metres(room.ratio[1]);
            render.room_height_m = metres(room.ratio[2]);
            render.room_rear_m = metres(room.rear);
            render.room_lower_m = metres(room.lower);
            render.room_ratio = None;
            render.room_ratio_rear = None;
            render.room_ratio_lower = None;
            render.room_scale_m = None;
        } else {
            // Metres hold a width of 1 (the width is the scale): a room
            // edited to another width keeps its ratio keys, which the run
            // played. In metres it would load at another radius with other
            // ratios: the same size, but not the same render (distances are
            // measured in ratio units). Its scale is stored next to the
            // ratios, so the next start plays it on whichever layout it
            // resolves.
            render.room_scale_m = Some(scale);
        }
    }
    if render.room_ratio.as_deref() == Some(DEFAULT_ROOM_RATIO) {
        render.room_ratio = None;
    }
    // VBAP spread tuning lives in the `vbap` param bag, as the live save
    // (`runtime_control::persist`) writes it; the legacy dedicated keys are
    // only read, as a migration. Move them into the bag here too, in the
    // precedence the config seed replays them with (legacy over bag).
    migrate_legacy_spread_keys(&mut render);
    renderer::config_fields::store_osc_enabled(&mut render, args.osc);
    // `--no-osc` given now is as explicit as an off the file held: kept, so
    // the file read later under `OMNIPHONY_OSC_PORT` stays off. (Off left
    // to the default stays out: the embedded engine's default is on.)
    if !args.osc && sources.is_explicit("no_osc") {
        render.osc = Some(false);
    }
    renderer::config_fields::osc_metering::store(&mut render, args.osc_metering);
    renderer::config_fields::osc_rx_port::store(&mut render, args.osc_rx_port);
    renderer::config_fields::osc_host::store(&mut render, &args.osc_host);
    renderer::config_fields::osc_bind::store(&mut render, &args.osc_bind);
    renderer::config_fields::osc_port::store(&mut render, args.osc_port);
    renderer::config_fields::continuous::store(&mut render, args.continuous);
    renderer::config_fields::bed_conform::store(&mut render, args.bed_conform);
    render.channel_render_mode = None;
    // Backend parameters and size-to-spread: override-only fields shared
    // with the runtime path.
    apply_render_cfg_overrides(&mut render, args);

    let global_opt = if global.loglevel.is_none() && global.log_format.is_none() {
        None
    } else {
        Some(global)
    };

    // Preserve everything the CLI does not model at the top level: named
    // profiles (docs/config-profiles.md — wiping them here would destroy
    // every non-active profile on `--save-config`) and unknown keys.
    Ok(Config {
        // A save stamps this build's own.
        schema_version: existing.and_then(|c| c.schema_version),
        global: global_opt,
        render: Some(render),
        active_profile: existing.and_then(|c| c.active_profile.clone()),
        profiles: existing.map(|c| c.profiles.clone()).unwrap_or_default(),
        extra: existing.map(|c| c.extra.clone()).unwrap_or_default(),
        // A sidecar mark, never written to the persistent file.
        live_from_parse_error: false,
        live_saved: false,
    })
}

/// Move the legacy VBAP spread keys (`vbap_spread_min/max`,
/// `spread_from_distance`, `spread_distance_range/curve`) into the `vbap` param
/// bag, where the live save keeps them. A legacy key overrides the bag entry,
/// as when the config seed migrates it at startup.
fn migrate_legacy_spread_keys(render: &mut renderer::config::RenderConfig) {
    use renderer::backend_params::ParamValue;
    let moves = [
        (
            "spread_min",
            render.vbap_spread_min.take().map(ParamValue::Float),
        ),
        (
            "spread_max",
            render.vbap_spread_max.take().map(ParamValue::Float),
        ),
        (
            "spread_from_distance",
            render.spread_from_distance.take().map(ParamValue::Bool),
        ),
        (
            "spread_distance_range",
            render.spread_distance_range.take().map(ParamValue::Float),
        ),
        (
            "spread_distance_curve",
            render.spread_distance_curve.take().map(ParamValue::Float),
        ),
    ];
    for (key, value) in moves {
        if let Some(value) = value {
            render
                .backend_params
                .entry("vbap".to_string())
                .or_default()
                .insert(key.to_string(), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::effective_to_config;
    use crate::cli::command::{Commands, ParsedCli};

    /// Parse an `orender render …` command line straight through clap, so the
    /// tests exercise the real defaults and value sources rather than a
    /// hand-rolled struct.
    fn render_invocation(extra: &[&str]) -> (ParsedCli, crate::cli::command::RenderArgs) {
        let argv = ["orender", "render"].iter().chain(extra).copied();
        let parsed = ParsedCli::parse_from(argv).expect("parse render args");
        let args = match parsed.cli.command {
            Commands::Render(ref a) => a.clone(),
            _ => unreachable!("explicit render subcommand"),
        };
        (parsed, *args)
    }

    /// A CLI save keeps an explicit `osc: false` with a LAN bind, with no
    /// TLS port and no `OMNIPHONY_OSC_PORT` at save time: the same file read
    /// later under that variable must not open the raw listener.
    #[test]
    fn a_cli_save_keeps_an_explicit_osc_off() {
        // Meaningful where OMNIPHONY_OSC_PORT is unset (CI); set, the off
        // must be kept all the same.
        let (cli, args) = default_render_invocation();
        let existing = renderer::config::Config {
            render: Some(renderer::config::RenderConfig {
                osc: Some(false),
                osc_bind: Some("0.0.0.0".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = effective_to_config(&args, &cli.render_sources(), &cli.cli, Some(&existing))
            .expect("build config");
        let render = out.render.expect("render section present");
        assert_eq!(render.osc, Some(false));
    }

    /// `--save-config render --no-osc` writes the off out, whatever the file
    /// said before (on, or nothing), with no TLS port and no environment port.
    #[test]
    fn a_cli_no_osc_is_saved_explicitly() {
        for before in [Some(true), None] {
            let (cli, args) = render_invocation(&["--no-osc"]);
            let existing = renderer::config::Config {
                render: Some(renderer::config::RenderConfig {
                    osc: before,
                    osc_bind: Some("0.0.0.0".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut args = args;
            let osc =
                super::resolve_osc_settings(existing.render.as_ref(), &args, &cli.render_sources());
            super::apply_osc_settings(&mut args, osc);
            let out = effective_to_config(&args, &cli.render_sources(), &cli.cli, Some(&existing))
                .expect("build config");
            assert_eq!(out.render.unwrap().osc, Some(false), "before: {before:?}");
        }
    }

    /// Build a fully-defaulted `render` arg set + `Cli`.
    fn default_render_invocation() -> (ParsedCli, crate::cli::command::RenderArgs) {
        render_invocation(&[])
    }

    /// Regression guard for the report's §8.2: `--save-config` must NOT erase
    /// fields the CLI cannot express. Previously `effective_to_config` rebuilt
    /// the config from scratch and dropped these; now it mutates the existing
    /// config, so they survive a save with no `--speaker-layout`.
    #[test]
    fn save_config_preserves_cli_unexpressible_fields() {
        let (cli, args) = default_render_invocation();

        let existing = renderer::config::RenderConfig {
            live_input: Some(renderer::config::LiveInputConfig {
                node: Some("omniphony_live".to_string()),
                ..Default::default()
            }),
            input_mode: Some(renderer::config::InputModeConfig::Pipewire),
            current_layout: Some(renderer::speaker_layout::SpeakerLayout {
                radius_m: 1.5,
                speakers: vec![],
            }),
            hybrid_external_backend: Some("cube".to_string()),
            experimental_distance_min_active_speakers: Some(3),
            distance_model_metric: Some("chebyshev".to_string()),
            render_backend: Some("barycenter".to_string()),
            ..Default::default()
        };
        let existing = renderer::config::Config {
            render: Some(existing),
            ..Default::default()
        };

        let out = effective_to_config(&args, &cli.render_sources(), &cli.cli, Some(&existing))
            .expect("build config");
        let render = out.render.expect("render section present");

        assert!(render.live_input.is_some(), "live_input erased");
        assert_eq!(
            render.input_mode,
            Some(renderer::config::InputModeConfig::Pipewire)
        );
        assert_eq!(
            render.current_layout.map(|l| l.radius_m),
            Some(1.5),
            "embedded current_layout erased"
        );
        assert_eq!(render.hybrid_external_backend.as_deref(), Some("cube"));
        assert_eq!(render.experimental_distance_min_active_speakers, Some(3));
        assert_eq!(render.distance_model_metric.as_deref(), Some("chebyshev"));
        assert_eq!(render.render_backend.as_deref(), Some("barycenter"));
    }

    /// `--save-config` must not destroy the named config profiles: they are
    /// typed top-level keys (not `extra`), so the rebuilt Config has to carry
    /// them over explicitly (docs/config-profiles.md).
    #[test]
    fn save_config_preserves_named_profiles() {
        let (cli, args) = default_render_invocation();

        let mut existing = renderer::config::Config {
            render: Some(renderer::config::RenderConfig::default()),
            active_profile: Some("headphones".to_string()),
            ..Default::default()
        };
        existing.profiles.insert(
            "headphones".to_string(),
            renderer::config::RenderConfig::default(),
        );
        existing.profiles.insert(
            "night".to_string(),
            renderer::config::RenderConfig {
                render_backend: Some("barycenter".to_string()),
                ..Default::default()
            },
        );

        let out = effective_to_config(&args, &cli.render_sources(), &cli.cli, Some(&existing))
            .expect("build config");
        assert_eq!(out.active_profile.as_deref(), Some("headphones"));
        assert_eq!(
            out.profiles.keys().cloned().collect::<Vec<_>>(),
            vec!["headphones".to_string(), "night".to_string()]
        );
        assert_eq!(
            out.profiles["night"].render_backend.as_deref(),
            Some("barycenter")
        );
    }

    /// A CLI value still wins and is persisted even when starting from an
    /// existing config.
    #[test]
    fn save_config_persists_pilot_field_from_args() {
        let (cli, args) = render_invocation(&["--vbap-distance-res", "12"]);
        let existing = renderer::config::Config {
            render: Some(renderer::config::RenderConfig {
                vbap_distance_res: Some(4),
                ..Default::default()
            }),
            ..Default::default()
        };

        let out = effective_to_config(&args, &cli.render_sources(), &cli.cli, Some(&existing))
            .expect("build config");
        assert_eq!(out.render.unwrap().vbap_distance_res, Some(12));
    }

    /// `osc: false` beside a `remote_control_port` survives a save: left
    /// out, the port alone would start the control server at the next run.
    #[test]
    fn save_config_keeps_an_explicit_osc_off_beside_a_remote_port() {
        let (cli, args) = default_render_invocation();
        assert!(!args.osc);
        let existing = renderer::config::Config {
            render: Some(renderer::config::RenderConfig {
                osc: Some(false),
                remote_control_port: Some(9443),
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = effective_to_config(&args, &cli.render_sources(), &cli.cli, Some(&existing))
            .expect("build config");
        let render = out.render.unwrap();
        assert_eq!(render.osc, Some(false));
        assert_eq!(render.remote_control_port, Some(9443));
    }

    /// A flag left at its default does not mask the file: the saved value is
    /// the file's, not clap's.
    #[test]
    fn save_config_keeps_file_values_the_command_line_does_not_set() {
        let (cli, args) = default_render_invocation();
        let existing = renderer::config::Config {
            render: Some(renderer::config::RenderConfig {
                master_gain: Some(-6.0),
                render_evaluation_mode: Some("precomputed_polar".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let out = effective_to_config(&args, &cli.render_sources(), &cli.cli, Some(&existing))
            .expect("build config");
        let render = out.render.unwrap();
        assert_eq!(render.master_gain, Some(-6.0));
        // Polar is the flag's default, but here it is the file's choice: it
        // must survive the save (it used to be dropped, and the next run then
        // followed the bridge's preferred cartesian table).
        assert_eq!(
            render.render_evaluation_mode.as_deref(),
            Some("precomputed_polar")
        );
    }

    /// The VBAP spread tuning is saved where the live save keeps it — the
    /// `vbap` param bag — never in the legacy dedicated keys the live save
    /// deletes; a legacy key in the file is migrated into the bag on the way.
    #[test]
    fn save_config_writes_spread_tuning_into_the_vbap_bag() {
        use renderer::backend_params::ParamValue;
        let (cli, args) = render_invocation(&["--vbap-spread-min", "0.25"]);
        let existing = renderer::config::Config {
            render: Some(renderer::config::RenderConfig {
                spread_distance_curve: Some(2.0),
                ..Default::default()
            }),
            ..Default::default()
        };

        let out = effective_to_config(&args, &cli.render_sources(), &cli.cli, Some(&existing))
            .expect("build config");
        let render = out.render.unwrap();
        assert_eq!(render.vbap_spread_min, None);
        assert_eq!(render.vbap_spread_max, None);
        assert_eq!(render.spread_from_distance, None);
        assert_eq!(render.spread_distance_range, None);
        assert_eq!(render.spread_distance_curve, None);
        let bag = &render.backend_params["vbap"];
        assert_eq!(bag.get("spread_min"), Some(&ParamValue::Float(0.25)));
        assert_eq!(
            bag.get("spread_distance_curve"),
            Some(&ParamValue::Float(2.0))
        );
        assert_eq!(bag.len(), 2, "only what the file or the flags set: {bag:?}");
    }

    /// An explicit spread flag reaches the renderer even when the file keeps
    /// that setting in the `vbap` param bag: the bag is replayed at startup
    /// and used to override the flag silently.
    #[test]
    fn an_explicit_spread_flag_beats_the_files_param_bag() {
        use renderer::backend_params::ParamValue;
        let (cli, args) = render_invocation(&["--vbap-spread-max", "0.5"]);
        let mut render = renderer::config::RenderConfig::default();
        render
            .backend_params
            .entry("vbap".to_string())
            .or_default()
            .insert("spread_max".to_string(), ParamValue::Float(1.0));
        super::apply_explicit_renderer_args(&mut render, &args, &cli.render_sources());

        let renderer = orender_engine::renderer_build::build_spatial_renderer(
            &orender_engine::renderer_build::HostBuildOptions::default(),
            renderer::speaker_layout::SpeakerLayout::preset("7.1.4").expect("preset"),
            48_000,
            bridge_api::RVbapCartesianDefaults {
                x_size: 9,
                y_size: 9,
                z_size: 5,
                z_neg_size: 0,
                allow_negative_z: false,
            },
            bridge_api::RVbapTableMode::Cartesian,
            Some(&render),
        )
        .expect("renderer");
        let bag = renderer.renderer_control().all_backend_params();
        assert_eq!(bag["vbap"].get("spread_max"), Some(&ParamValue::Float(0.5)));
    }

    /// The renderer is built from the render section with the explicit flags
    /// written over it, and nothing else: with no flags, the section is the
    /// file's, so the two hosts build the same renderer (the build reads
    /// nothing but the section, `build_spatial_renderer`).
    #[test]
    fn the_renderer_is_built_from_the_section_with_the_explicit_flags() {
        let file = renderer::config::RenderConfig {
            master_gain: Some(-6.0),
            room_ratio: Some("1.0,1.5,0.8".to_string()),
            options: renderer::options::DeclaredOptionsConfig {
                auto_gain: Some(true),
                ..Default::default()
            },
            render_evaluation_mode: Some("precomputed_cartesian".to_string()),
            vbap_distance_model: Some("linear".to_string()),
            ..Default::default()
        };
        let resolve = |extra: &[&str]| {
            let (cli, args) = render_invocation(extra);
            let mut render = file.clone();
            crate::cli::options::store_given_values(
                &mut render,
                &cli.render_sources().option_values(),
            )
            .expect("valid flags");
            super::apply_explicit_renderer_args(&mut render, &args, &cli.render_sources());
            render
        };

        assert_eq!(format!("{:?}", resolve(&[])), format!("{file:?}"));

        let cli = resolve(&[
            "--master-gain",
            "0",
            "--no-auto-gain",
            "--render-evaluation-mode",
            "precomputed_polar",
        ]);
        // An explicit default still beats the file (a registry option at its
        // default is stored as its absence, which the build reads as the
        // default).
        assert_eq!(cli.master_gain, Some(0.0));
        assert!(
            !cli.options
                .auto_gain
                .unwrap_or(renderer::options::defaults::auto_gain)
        );
        assert_eq!(
            cli.render_evaluation_mode.as_deref(),
            Some("precomputed_polar")
        );
        // Untouched by the flags: the file's.
        assert_eq!(cli.room_ratio.as_deref(), Some("1.0,1.5,0.8"));
        assert_eq!(cli.vbap_distance_model.as_deref(), Some("linear"));
    }

    /// Room flags reach the renderer as given, a width other than 1 and
    /// explicit rear and lower ratios included, whether the file sets no room
    /// or one in metres (which a load derives into ratios).
    #[test]
    fn room_flags_reach_the_renderer_as_given() {
        let flags = [
            "--room-ratio",
            "2,6,2",
            "--room-ratio-rear",
            "4",
            "--room-ratio-lower",
            "1",
        ];
        let mut in_metres = renderer::config::RenderConfig {
            room_width_m: Some(4.0),
            room_front_m: Some(5.0),
            room_rear_m: Some(3.0),
            room_height_m: Some(2.5),
            room_lower_m: Some(1.0),
            ..Default::default()
        };
        in_metres.normalize_room_meters();
        for file in [renderer::config::RenderConfig::default(), in_metres] {
            let (cli, args) = render_invocation(&flags);
            let mut render = file.clone();
            crate::cli::options::store_given_values(
                &mut render,
                &cli.render_sources().option_values(),
            )
            .expect("valid flags");
            super::apply_explicit_renderer_args(&mut render, &args, &cli.render_sources());
            // The room the build reads: the ratio keys, as given.
            let room = renderer::config_fields::room::parse(
                render
                    .room_ratio
                    .as_deref()
                    .unwrap_or(renderer::config_fields::room::DEFAULT_RATIO),
                render.room_ratio_rear,
                render.room_ratio_lower,
                render.room_ratio_center_blend,
            )
            .expect("room parses");
            assert_eq!(room.ratio, [2.0, 6.0, 2.0], "{file:?}");
            assert_eq!(room.rear, 4.0);
            assert_eq!(room.lower, 1.0);
            // The live seed reads the same room.
            assert_eq!(renderer::config_fields::room::resolve(&render), Ok(room));
        }
    }

    /// The `file` output backend destination + format survive a save → load
    /// round-trip: `effective_to_config` persists them, `merge_render_config`
    /// reads them back into a fresh (un-overridden) arg set.
    #[test]
    fn file_backend_args_round_trip_through_config() {
        use crate::cli::command::{OutputBackend, OutputFileFormatArg};

        // Save direction.
        let parsed = ParsedCli::parse_from([
            "orender",
            "render",
            "--output-backend",
            "file",
            "--output-file",
            "/tmp/out.caf",
            "--output-file-format",
            "caf",
        ])
        .expect("parse file-backend args");
        let cli = parsed.cli.clone();
        let args = match cli.command {
            Commands::Render(ref a) => a.clone(),
            _ => unreachable!("render subcommand"),
        };
        let out =
            effective_to_config(&args, &parsed.render_sources(), &cli, None).expect("build config");
        let render = out.render.expect("render section present");
        assert_eq!(render.output_backend.as_deref(), Some("file"));
        assert_eq!(render.output_file.as_deref(), Some("/tmp/out.caf"));
        assert_eq!(render.output_file_format.as_deref(), Some("caf"));

        // Load direction: merge into fresh defaults with no CLI overrides.
        let defaults = ParsedCli::parse_from(["orender", "render"]).expect("parse defaults");
        let mut merged = match defaults.cli.command {
            Commands::Render(ref a) => a.clone(),
            _ => unreachable!("render subcommand"),
        };
        super::merge_render_config(&render, &mut merged, &defaults.render_sources());
        assert_eq!(merged.output_backend, Some(OutputBackend::File));
        assert_eq!(merged.output_file, "/tmp/out.caf");
        assert_eq!(merged.output_file_format, OutputFileFormatArg::Caf);
    }
}
