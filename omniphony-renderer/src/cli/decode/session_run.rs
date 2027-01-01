//! `orender render`: one run after another of the render host
//! ([`crate::cli::sync_host`]), each resolved from the command line and the
//! config as it stands when the run starts (a restart from the config, a
//! reload, begins another).

use super::config_resolution::{
    apply_explicit_renderer_args, apply_osc_settings, apply_render_cfg_overrides,
    effective_to_config, merge_render_config, resolve_osc_settings, table_flags,
};
use crate::cli::command::{Cli, OutputBackend, RenderArgSources, RenderArgs};
use anyhow::Result;
use orender_engine::bridge_loader::{load_bridges, resolve_bridges};
use renderer::gain_tables::file_config::differing_groups;
use renderer::gain_tables::{ReadAhead, TableFile};

/// Everything one render iteration resolves from the command line and the
/// config file before it starts.
struct ResolvedRun {
    config_path: Option<std::path::PathBuf>,
    /// The args with the config folded in (flag > config > default).
    args: RenderArgs,
    /// The config file as this run loaded it (live-handoff sidecar included):
    /// the base `--save-config` writes the flags over.
    config: renderer::config::Config,
    /// It carries the unsaved state of a live handoff (a clean handoff, which
    /// only says which profile ran, does not): what runs is unsaved.
    live_restored: bool,
    /// The render section this run uses: the file with the CLI flags applied.
    render_cfg: renderer::config::RenderConfig,
}

/// `table_read_ahead`: the gain table file [`check_table_file`] has read.
fn resolve_effective_decode_args(
    args: &RenderArgs,
    cli: &Cli,
    arg_sources: &RenderArgSources<'_>,
    table_read_ahead: Option<ReadAhead>,
) -> Result<ResolvedRun> {
    let config_path = cli
        .config
        .clone()
        .or_else(renderer::config::default_config_path);
    // Sidecar-aware load: when a yielded predecessor handed over unsaved live
    // state, the args fold and the render config below must both see it, or
    // the renderer would start on the base file and silently undo the handoff.
    let (config, live_restored) = config_path
        .as_deref()
        .map(renderer::config::Config::load_or_default_with_live)
        .unwrap_or_default();

    let mut render_cfg = config.render.clone().unwrap_or_default();
    render_cfg.table_read_ahead = table_read_ahead;
    // The settings of the file are not this machine's to save.
    if cli.save_config {
        table_flags(args).put_over(&mut render_cfg);
    } else {
        orender_engine::table_file::take_file_config_or_own(&mut render_cfg, &table_flags(args));
    }
    // The registered options given as flags go into the render section
    // first, through their rows; the args below are resolved from it.
    crate::cli::options::store_given_values(&mut render_cfg, &arg_sources.option_values())?;

    let mut effective = args.clone();
    merge_render_config(&render_cfg, &mut effective, arg_sources);
    let osc = resolve_osc_settings(config.render.as_ref(), &effective, arg_sources);
    apply_osc_settings(&mut effective, osc);

    apply_render_cfg_overrides(&mut render_cfg, &effective);
    apply_explicit_renderer_args(&mut render_cfg, &effective, arg_sources);
    Ok(ResolvedRun {
        config_path,
        args: effective,
        config,
        live_restored,
        render_cfg,
    })
}

fn maybe_save_effective_config(
    cli: &Cli,
    run: &ResolvedRun,
    arg_sources: &RenderArgSources<'_>,
) -> Result<bool> {
    if !cli.save_config {
        return Ok(false);
    }

    let path = run.config_path.clone().ok_or_else(|| {
        anyhow::anyhow!("Cannot determine config path; use --config to specify one")
    })?;

    // `run.config` reads a file that fails to parse as defaults; writing over
    // it would lose the user's layout and profiles.
    renderer::config::Config::load_for_update(&path)?;
    // Nor over a fixed file when this run restored the live state a previous
    // instance handed over while it ran on that fallback.
    if run.config.live_from_parse_error {
        anyhow::bail!(
            "the live state restored for {} is the built-in defaults a previous instance fell \
             back to; reload the config before saving it",
            path.display()
        );
    }
    let config = effective_to_config(&run.args, arg_sources, cli, Some(&run.config))?;
    config.save(&path)?;
    log::info!("Config written to: {}", path.display());
    if let Some(saved) = &config.render
        && saved.vbap_table_config == Some(true)
    {
        // Against the same section saved without a flag, which writes some
        // settings in another form: a layout that is a link is embedded.
        let before = run.config.render.clone().unwrap_or_default();
        let no_flag = RenderArgSources::default();
        let mut args = run.args.clone();
        args.speaker_layout = None;
        merge_render_config(&before, &mut args, &no_flag);
        // (A link that a flag replaces may lead nowhere.)
        let before = effective_to_config(&args, &no_flag, cli, Some(&run.config))
            .ok()
            .and_then(|config| config.render)
            .unwrap_or(before);
        let given = differing_groups(saved, &before);
        if !given.is_empty() {
            log::warn!(
                "the next run takes these settings from the gain table file, not those just \
                 saved, unless their flags are given again: {}",
                given.join(", ")
            );
        }
    }
    Ok(true)
}

/// What the host is given for a `render` run: the source the config's
/// `input_mode` names (the PipeWire sink on orender's clock, or the input
/// pipe followed on its writer's), the latency target, the output device and
/// the OSC server, as this run resolved them.
///
/// The engine is built on the config as this run resolved it, so the flags
/// reach it as they reach the legacy host: the registered options, the
/// renderer flags, the presentation, the speaker layout file and the channel
/// render mode.
///
/// The input is the PipeWire sink, or INPUT: a regular file or `-` (standard
/// input), read to its end with no clock, or a pipe. The output is the
/// PipeWire device or the `file` backend; a file out without `--continuous`
/// is an offline render, of INPUT.
fn host_config_from(
    args: &RenderArgs,
    config: &renderer::config::Config,
    live_restored: bool,
    render_cfg: &renderer::config::RenderConfig,
    config_path: Option<&std::path::Path>,
) -> Result<crate::cli::sync_host::HostConfig> {
    use crate::cli::command::OutputFileFormatArg;
    use crate::cli::sync_host::{
        HostConfig, InputRequest, OutputKind, resolve_realign_threshold_ms, resolve_source_clock,
        resolve_target_latency_ms,
    };
    use renderer::config::InputModeConfig;

    let backend = args.output_backend.or_else(OutputBackend::platform_default);
    let output = match backend {
        Some(OutputBackend::File) => OutputKind::File {
            destination: args.output_file.clone(),
            format: match args.output_file_format {
                OutputFileFormatArg::RawF32 => audio_output::FileSinkFormat::RawF32,
                OutputFileFormatArg::Caf => audio_output::FileSinkFormat::Caf,
            },
        },
        Some(OutputBackend::Unsupported) | None => {
            anyhow::bail!(
                "no realtime output backend on this platform: use `--output-backend file`"
            )
        }
        // This platform's device: PipeWire, ASIO or WASAPI, CoreAudio.
        Some(_) => OutputKind::Device,
    };
    // An offline render — a file out, once — reads its INPUT whatever the
    // config's input mode says: the live sink is none of its business.
    let offline = output != OutputKind::Device && !args.continuous;
    // The input as the config states it; the run starts on what that names,
    // and its controls start from it.
    let live = render_cfg.live_input.as_ref();
    let input_request = InputRequest {
        mode: match render_cfg.input_mode_or_default() {
            InputModeConfig::Bridge => audio_input::InputMode::Bridge,
            InputModeConfig::Pipewire => audio_input::InputMode::Pipewire,
        },
        node: live.and_then(|l| l.node.clone()),
        description: live.and_then(|l| l.description.clone()),
        // (Bounded as a client's write of the option is.)
        carrier_channels: live
            .and_then(|l| l.carrier_channels)
            .filter(|channels| *channels >= audio_input::CARRIER_MIN_CHANNELS)
            .map(|channels| channels.min(audio_input::CARRIER_MAX_CHANNELS)),
    };
    let drain_pipe = !args.no_drain_pipe;
    let source = if offline {
        InputRequest {
            mode: audio_input::InputMode::Bridge,
            ..input_request.clone()
        }
    } else {
        input_request.clone()
    }
    .source(args.input.clone(), drain_pipe, None)?;
    // What the engine is built on: this run's render section (the file with
    // the flags folded in) in place of the file's, and the presentation,
    // which the args resolution keeps on its own.
    let mut effective = render_cfg.clone();
    renderer::config_fields::presentation::store(&mut effective, &args.presentation);
    let resolved = renderer::config::Config {
        render: Some(effective),
        ..config.clone()
    };
    Ok(HostConfig {
        config_path: config_path.map(std::path::Path::to_path_buf),
        resolved_config: Some((resolved, live_restored)),
        speaker_layout: args.speaker_layout.clone(),
        channel_render_mode: Some(args.channel_render_mode.into()),
        bridge_paths: args.bridge_paths.clone(),
        source,
        input_request,
        input_path: args.input.clone(),
        drain_pipe,
        output_file: render_cfg.output_file.clone(),
        log_object_positions: args.log_object_positions,
        target_latency_ms: resolve_target_latency_ms(None, args.latency_target_ms),
        loop_bandwidth_hz: render_cfg.loop_bandwidth_hz.map(f64::from),
        realign_threshold_ms: resolve_realign_threshold_ms(render_cfg.realign_threshold_ms),
        output_target: args.output_device.clone(),
        // (0 is the option's way of saying unset.)
        output_rate_hz: args
            .output_sample_rate
            .or(render_cfg.output_sample_rate)
            .filter(|hz| *hz > 0),
        output,
        source_clock: resolve_source_clock(render_cfg.source_clock.as_deref()),
        continuous: args.continuous,
        offline,
        quantum: device_quantum(args),
        osc: orender_engine::OscSettings {
            enabled: args.osc,
            host: args.osc_host.clone(),
            port_out: args.osc_port,
            port_in: args.osc_rx_port,
            metering: args.osc_metering,
            bind: orender_engine::osc_settings::parse_osc_bind(&args.osc_bind)
                .unwrap_or(std::net::Ipv4Addr::LOCALHOST),
            remote_control: orender_engine::osc_settings::resolve_remote_control(Some(render_cfg)),
        },
        seconds: None,
        report_every: 0.0,
    })
}

/// The device cycle a run asks for (frames at 48 kHz): PipeWire's quantum
/// where there is one to ask for.
fn device_quantum(args: &RenderArgs) -> u32 {
    #[cfg(target_os = "linux")]
    let quantum = args.pw_quantum;
    #[cfg(not(target_os = "linux"))]
    let quantum = {
        let _ = args;
        None
    };
    quantum.unwrap_or(1024)
}

/// [`host_config_from`] for a resolved run.
fn host_config(run: &ResolvedRun) -> Result<crate::cli::sync_host::HostConfig> {
    host_config_from(
        &run.args,
        &run.config,
        run.live_restored,
        &run.render_cfg,
        run.config_path.as_deref(),
    )
}

/// Say once, for the life of the process, which keys of the config are no
/// longer used. They are left in the file: nothing here removes them.
fn warn_of_retired_keys(render_cfg: &renderer::config::RenderConfig) {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let keys = render_cfg.retired_keys();
    if keys.is_empty() || SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    log::warn!(
        "config: {} key(s) are no longer used and are ignored (the output now holds an \
         end-to-end latency, `latency_target`, instead of tuning a resampler): {}",
        keys.len(),
        keys.join(", ")
    );
}

/// Refuse a gain table file that cannot be used when `--vbap-table` names it,
/// or when the run is to take its config from it, by the flag or by the key:
/// it would render something else than asked. A file the config names for its
/// tables alone never stops a run, in this host or in liborender
/// (`renderer_build::seed_table_file`), which computes the same.
///
/// The section is the one the config file has: what a running instance hands
/// over when it gives up its port is not known yet, and a run that has taken it
/// goes on with a warning rather than lose it.
///
/// Returns the file, where it had to be read, for the run to use.
fn check_table_file(args: &RenderArgs, cli: &Cli) -> Result<Option<ReadAhead>> {
    let mut render = cli
        .config
        .clone()
        .or_else(renderer::config::default_config_path)
        .and_then(|path| renderer::config::Config::load_or_default(&path).render)
        .unwrap_or_default();
    orender_engine::table_file::try_file_config(&mut render, &table_flags(args))?;
    if let Some(path) = &args.vbap_table
        && render.table_read_ahead.is_none()
    {
        render.table_read_ahead = Some(ReadAhead::new(TableFile::read(path)?));
    }
    Ok(render.table_read_ahead)
}

/// One `render` run. Returns the bridges it ended on, for a restart from the
/// config.
///
/// A run whose decoder bridges cannot be loaded has nothing to decode with.
/// With OSC on it stays up all the same, idle, with the error published: a
/// client can then set a working bridge path and reload. Without OSC there is
/// nobody to tell, and it is an error.
fn run_once(
    run: &ResolvedRun,
    session: &mut crate::cli::sync_host::HostSession,
) -> Result<Vec<std::path::PathBuf>> {
    let config = host_config(run)?;
    warn_of_retired_keys(&run.render_cfg);
    let _shutdown = sys::shutdown::ShutdownHandle::install()?;
    let bridges =
        resolve_bridges(&run.args.bridge_paths, &[]).and_then(|request| load_bridges(&request));
    let ended = match bridges {
        Ok(_) => {
            log::info!("Rendering ({:?})", config.source);
            crate::cli::sync_host::run(&config, session)?
        }
        Err(err) if run.args.osc => crate::cli::sync_host::run_without_bridge(&config, &err)?,
        Err(err) => return Err(err.context("format bridge unavailable")),
    };
    Ok(ended.bridge_paths)
}

/// Pre-flight OSC port negotiation, run BEFORE any config load of a render
/// iteration: a yielded holder writes its live-state sidecar while still
/// holding the port, and everything downstream (args fold, render-config
/// seeding) must see that sidecar. OSC enablement and the RX port are never
/// live-modified, so peeking them from the base config is exact.
fn negotiate_osc_port_if_enabled(args: &RenderArgs, cli: &Cli, arg_sources: &RenderArgSources<'_>) {
    let config_path = cli
        .config
        .clone()
        .or_else(renderer::config::default_config_path);
    let render_cfg = config_path
        .as_deref()
        .map(renderer::config::Config::load_or_default)
        .unwrap_or_default()
        .render;
    // The same resolution the run itself folds into its args.
    let osc = resolve_osc_settings(render_cfg.as_ref(), args, arg_sources);
    if osc.enabled {
        let _ = orender_engine::osc::negotiate_rx_port(osc.bind, osc.port_in);
    }
}

pub fn cmd_render(args: &RenderArgs, cli: &Cli, arg_sources: &RenderArgSources<'_>) -> Result<()> {
    sys::shutdown::set_yieldable(args.osc_yield);
    sys::shutdown::set_restartable(true);
    let mut restart_bridge_path_override: Option<Vec<std::path::PathBuf>> = None;
    let mut session = crate::cli::sync_host::HostSession::default();
    // Once, before another instance is asked for its port and its unsaved
    // state. A restart goes on without the file if it has gone since.
    let mut table_read_ahead = if cli.save_config {
        None
    } else {
        check_table_file(args, cli)?
    };
    loop {
        negotiate_osc_port_if_enabled(args, cli, arg_sources);
        let read_ahead = table_read_ahead.take();
        let mut run = resolve_effective_decode_args(args, cli, arg_sources, read_ahead)?;
        if let Some(bridge_path) = restart_bridge_path_override.take() {
            run.args.bridge_paths = bridge_path;
        }

        if maybe_save_effective_config(cli, &run, arg_sources)? {
            return Ok(());
        }

        let bridge_path_after_run = run_once(&run, &mut session)?;

        if sys::ShutdownHandle::is_restart_from_config_requested() {
            sys::ShutdownHandle::clear_restart_from_config();
            if sys::ShutdownHandle::is_requested() {
                return Ok(());
            }
            restart_bridge_path_override = Some(bridge_path_after_run);
            // reload_config discards live state: forget any consumed handoff
            // overlay so the next iteration re-reads the config from disk. (A
            // restart that keeps the live state wrote a fresh sidecar on the
            // way down, which the next iteration reads before the cache.)
            if let Some(path) = run.config_path.as_deref() {
                renderer::config::clear_live_overlay_cache(path);
            }
            log::info!("Restarting render pipeline from config");
            continue;
        }

        return Ok(());
    }
}

#[cfg(test)]
mod room_scale_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::command::{Commands, ParsedCli};

    /// A `render` run takes its source from the config's
    /// input mode: the PipeWire sink under the configured name (orender's
    /// clock), or the input pipe (its writer's clock); and its latency,
    /// device and OSC server from what the run resolved.
    #[test]
    fn the_host_is_given_what_the_render_run_resolved() {
        use crate::cli::sync_host::Source;
        let parse = |argv: &[&str]| match ParsedCli::parse_from(argv.iter().copied())
            .expect("parse render args")
            .cli
            .command
        {
            Commands::Render(args) => args,
            _ => unreachable!("render subcommand"),
        };
        let config = |yaml: &str| -> renderer::config::RenderConfig {
            serde_yaml_ng::from_str(yaml).expect("render config")
        };

        let mut args = parse(&[
            "orender",
            "render",
            "in.pipe",
            "--osc",
            "--osc-port",
            "9123",
            "--presentation",
            "3",
            "--speaker-layout",
            "room.yaml",
            "--channel-render-mode",
            "host",
        ]);
        args.latency_target_ms = Some(80);
        args.output_device = Some("dac".into());
        let file = renderer::config::Config::default();
        let sink = host_config_from(
            &args,
            &file,
            false,
            &config(
                "input_mode: pipewire\nlive_input:\n  node: my-sink\nmaster_gain: -6.0\n\
                 loop_bandwidth_hz: 0.01\nrealign_threshold_ms: 35.0\n",
            ),
            None,
        )
        .expect("a PipeWire run");
        assert_eq!(
            sink.source,
            Source::OwnSink {
                node_name: "my-sink".into(),
                description: "Omniphony Bridge Input".into(),
                session_priority: None,
                carrier_channels: None,
            }
        );
        assert_eq!(sink.target_latency_ms, 80.0);
        assert_eq!(sink.output_rate_hz, None);
        // A carrier sink is the config's `live_input.carrier_channels`,
        // bounded as the option is: too few channels to hold a burst's
        // preamble ask for none, too many for the most there are.
        let carrier = |channels: u32| {
            host_config_from(
                &args,
                &file,
                false,
                &config(&format!(
                    "input_mode: pipewire
live_input:
  carrier_channels: {channels}
"
                )),
                None,
            )
            .expect("a carrier sink run")
            .source
        };
        for (asked, got) in [(16, Some(16)), (2, None), (500, Some(64))] {
            assert!(
                matches!(carrier(asked), Source::OwnSink { carrier_channels, .. } if carrier_channels == got),
                "{asked} channels"
            );
        }
        let at_96k = host_config_from(
            &args,
            &file,
            false,
            &config("output_sample_rate: 96000\n"),
            None,
        )
        .expect("a run at a device rate asked for");
        assert_eq!(at_96k.output_rate_hz, Some(96_000));
        assert_eq!(sink.output_target.as_deref(), Some("dac"));
        assert!(sink.osc.enabled);
        assert_eq!(sink.osc.port_out, 9123);
        assert_eq!(sink.loop_bandwidth_hz, Some(f64::from(0.01f32)));
        assert_eq!(sink.realign_threshold_ms, 35.0);
        // The engine is built on this run's render section, flags included:
        // not on a second reading of the file.
        let (resolved, live_restored) = sink.resolved_config.as_ref().expect("resolved");
        assert!(!live_restored);
        let render = resolved.render.as_ref().expect("the run's render section");
        assert_eq!(render.master_gain, Some(-6.0));
        assert_eq!(render.presentation, Some(3));
        assert_eq!(
            sink.speaker_layout.as_deref(),
            Some(std::path::Path::new("room.yaml"))
        );
        assert_eq!(
            sink.channel_render_mode,
            Some(renderer::live_params::ChannelRenderMode::Host)
        );

        // No input mode is the pipe; no latency target is the host's default.
        args.latency_target_ms = None;
        let pipe = host_config_from(&args, &file, false, &config("{}"), None).expect("a pipe run");
        assert_eq!(
            pipe.source,
            Source::Pipe {
                path: "in.pipe".into(),
                drain: true,
            }
        );
        assert_eq!(pipe.target_latency_ms, 150.0);

        // A file out, once: an offline render of INPUT, whatever the input
        // mode says. A path that is a regular file is read to its end.
        use crate::cli::sync_host::OutputKind;
        let input = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        args.input = Some(input.clone());
        args.output_backend = Some(OutputBackend::File);
        args.output_file = "out.f32".into();
        let offline = host_config_from(
            &args,
            &file,
            false,
            &config("input_mode: pipewire\nsource_clock: none\n"),
            None,
        )
        .expect("an offline run");
        assert_eq!(offline.source, Source::File { path: input });
        assert_eq!(
            offline.output,
            OutputKind::File {
                destination: "out.f32".into(),
                format: audio_output::FileSinkFormat::RawF32,
            }
        );
        assert!(offline.offline && !offline.continuous);
        assert_eq!(
            offline.source_clock,
            audio_output::control::SourceClock::None
        );
        // Standard input is a file too; the same output kept up for more
        // streams is not offline, and takes the configured input.
        args.input = Some("-".into());
        args.continuous = true;
        let live = host_config_from(&args, &file, false, &config("{}"), None).expect("live");
        assert_eq!(live.source, Source::File { path: "-".into() });
        assert!(!live.offline && live.continuous);
    }

    /// What plays once a client has set an output setting, or taken it back,
    /// is what the next launch on the config then saved plays. No file named
    /// is none written, live and on a launch: standard output is asked for,
    /// with `-`.
    #[test]
    fn an_output_edit_plays_what_the_saved_config_relaunches() {
        use crate::cli::sync_host::{Controls, OutputKind};
        use renderer::config::{Config, RenderConfig};
        use renderer::options::RawOptionValue::{Null, Str};
        let launch = |render: &RenderConfig| {
            let parsed =
                ParsedCli::parse_from(["orender", "render", "in.pipe"]).expect("parse render args");
            let Commands::Render(mut args) = parsed.cli.command.clone() else {
                unreachable!("render subcommand")
            };
            merge_render_config(render, &mut args, &parsed.render_sources());
            host_config_from(&args, &Config::default(), false, render, None).expect("a host config")
        };
        let file = |destination: &str, format| OutputKind::File {
            destination: destination.into(),
            format,
        };
        use audio_output::FileSinkFormat::{Caf, RawF32};
        let named = "{output_backend: file, output_file: a.caf, output_file_format: caf}";
        let unnamed = "{output_backend: file}";
        let cases = [
            (
                named,
                vec![("output_backend", Str("device")), ("output_backend", Null)],
                OutputKind::Device,
            ),
            (
                named,
                vec![("output_file", Str("b.caf")), ("output_file", Null)],
                file("", Caf),
            ),
            (named, vec![("output_file", Str(""))], file("", Caf)),
            (named, vec![("output_file", Str("-"))], file("-", Caf)),
            (
                named,
                vec![
                    ("output_file_format", Str("raw_f32")),
                    ("output_file_format", Null),
                ],
                file("a.caf", RawF32),
            ),
            (unnamed, vec![], file("", RawF32)),
            (unnamed, vec![("output_file", Str("-"))], file("-", RawF32)),
            // The device, then a file nobody has named yet.
            (
                "{}",
                vec![("output_backend", Str("file"))],
                file("", RawF32),
            ),
        ];
        for (yaml, set, expected) in cases {
            let mut render: RenderConfig = serde_yaml_ng::from_str(yaml).expect("render config");
            let controls =
                Controls::new(&launch(&render), renderer::test_support::fixture_control());
            let handler = controls.handler();
            for write in &set {
                handler.apply_options(std::slice::from_ref(write));
            }
            assert_eq!(
                controls.settings().output,
                expected,
                "{yaml}, {set:?}: live"
            );

            handler.amend_saved_config(&mut render);
            let saved = serde_yaml_ng::to_string(&render).expect("serialised");
            let read: RenderConfig = serde_yaml_ng::from_str(&saved).expect("read back");
            assert_eq!(launch(&read).output, expected, "{yaml}, {set:?}: {saved}");
        }
    }

    /// `--save-config` runs nothing, so it reads no table: it writes the flag's
    /// path, and keeps the file's.
    #[test]
    fn save_config_keeps_the_gain_table_file() {
        let dir = renderer::test_support::TempDir::new("precomputed-table-save");
        let path = dir.join("config.yaml");
        let saved = |flags: &[&str]| {
            std::fs::write(&path, "render:\n  osc: false\n  vbap_table: key.vbap\n")
                .expect("write config");
            let mut argv = vec![
                "orender",
                "--config",
                path.to_str().expect("utf-8 path"),
                "--save-config",
                "render",
            ];
            argv.extend_from_slice(flags);
            argv.push("in.pipe");
            let parsed = ParsedCli::parse_from(argv).expect("parse render args");
            let Commands::Render(args) = &parsed.cli.command else {
                unreachable!("render subcommand")
            };
            cmd_render(args, &parsed.cli, &parsed.render_sources()).expect("saved");
            renderer::config::Config::load_or_default(&path)
                .render
                .and_then(|render| render.vbap_table)
        };
        assert_eq!(saved(&[]), Some("key.vbap".into()));
        assert_eq!(
            saved(&["--vbap-table", "flag.vbap"]),
            Some("flag.vbap".into())
        );
    }

    fn published_state(
        control: &std::sync::Arc<renderer::live_params::RendererControl>,
        has_host_audio: bool,
    ) -> std::collections::BTreeMap<String, Vec<rosc::OscType>> {
        let mut state: std::collections::BTreeMap<_, _> =
            runtime_control::snapshot::build_live_state_bundle(
                control,
                has_host_audio,
                has_host_audio,
            )
            .into_iter()
            .filter_map(|packet| match packet {
                rosc::OscPacket::Message(msg) => Some((msg.addr, msg.args)),
                rosc::OscPacket::Bundle(_) => None,
            })
            .collect();
        state.insert(
            "object_generators".into(),
            vec![rosc::OscType::String(control.object_generators_json())],
        );
        state.insert(
            "phantom".into(),
            vec![rosc::OscType::String(control.phantom_json())],
        );
        state
    }

    /// Both hosts come up without a bridge through the same runtime
    /// (`orender_engine::degraded::NoBridgeRuntime`) and publish the same
    /// state — layout, bridge error and path, config path/status/profiles,
    /// seeded runtime state, catalogues — save for what is each host's own:
    /// the embedded host's C-ABI, the CLI's input pipe, audio/input domains
    /// and faster monitoring cadence. The embedded setup is the one liborender
    /// builds (`NoBridgeSetup::embedded_after_failed_start` reads the config
    /// as this test does); this host's is the one its run
    /// without a bridge keeps up.
    #[test]
    fn both_hosts_publish_the_same_no_bridge_state() {
        const HOST_SPECIFIC: &[&str] = &[
            runtime_control::osc_contract::STATE_RENDER_ABI,
            runtime_control::osc_contract::STATE_INPUT_PIPE,
            runtime_control::osc_contract::STATE_MONITORING,
            runtime_control::osc_contract::STATE_CAPABILITIES,
        ];
        let dir =
            std::env::temp_dir().join(format!("orender-no-bridge-parity-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let config = dir.join("config.yaml");
        // A bridge path of its own (the flag's is unsaved state in both
        // hosts), a seeded field, and a small grid so the renderers build fast.
        std::fs::write(
            &config,
            "render:
  bridge_path: /nonexistent/libconfig_bridge.so
  ramp_mode: sample
  evaluation_cartesian_x_size: 9
  evaluation_cartesian_y_size: 9
  evaluation_cartesian_z_size: 5
",
        )
        .expect("write config");
        let rx_port = std::net::UdpSocket::bind("127.0.0.1:0")
            .and_then(|socket| socket.local_addr())
            .expect("free port")
            .port()
            .to_string();
        // Where the state is broadcast: a socket of the test's own, never the
        // default port (9000, or the shell's OMNIPHONY_OSC_PORT) a live
        // instance may be listening on.
        let sink = std::net::UdpSocket::bind("127.0.0.1:0").expect("sink socket");
        let tx_port = sink.local_addr().expect("sink address").port().to_string();
        let bridge = "/nonexistent/libnone_bridge.so";
        let error = format!("bridge path '{bridge}' does not exist");

        let parsed = ParsedCli::parse_from([
            "orender",
            "--config",
            config.to_str().expect("utf-8 path"),
            "render",
            "--output-backend",
            "file",
            "--bridge-path",
            bridge,
            "--osc",
            "--osc-port",
            &tx_port,
            "--osc-rx-port",
            &rx_port,
            "in.thd",
        ])
        .expect("parse render args");
        let Commands::Render(args) = &parsed.cli.command else {
            unreachable!("render subcommand")
        };
        let run = resolve_effective_decode_args(args, &parsed.cli, &parsed.render_sources(), None)
            .expect("resolved");
        let host_config = host_config(&run).expect("a run's config");
        let (runtime, _controls) = crate::cli::sync_host::no_bridge_runtime(&host_config, &error)
            .expect("CLI no-bridge runtime");
        let cli_control = runtime.control();
        let (_renderer, osc) = runtime.into_parts();
        assert!(
            osc.as_ref().is_some_and(|osc| osc.is_listening()),
            "the CLI's no-bridge runtime serves OSC"
        );

        let (embedded_config, embedded_restored) =
            renderer::config::Config::load_or_default_with_live(&config);
        let embedded =
            orender_engine::NoBridgeRuntime::build(orender_engine::NoBridgeSetup::embedded(
                Some(config.clone()),
                Some(embedded_config),
                embedded_restored,
                None,
                vec![bridge.into()],
                48_000,
                error.clone(),
                Some((0, 1)),
            ))
            .expect("embedded no-bridge runtime");
        let embedded_control = embedded.control();

        assert_eq!(cli_control.bridge_error(), Some(error));
        assert_eq!(
            cli_control.bridge_paths(),
            [std::path::PathBuf::from(bridge)]
        );
        // Two instances, each with its own epoch (`/state/profiles`), set here
        // by the one that listens: only the rest is compared.
        embedded_control.set_instance_epoch(cli_control.instance_epoch());
        let mut cli_state = published_state(&cli_control, true);
        let mut embedded_state = published_state(&embedded_control, false);
        // Both publish the embedded engine's own options (`decode_thread`):
        // the standalone host leaves them inert, and a client sets them there.
        for (host, state) in [("cli", &cli_state), ("embedded", &embedded_state)] {
            match state
                .get(runtime_control::osc_contract::STATE_OPTIONS_SCHEMA)
                .and_then(|args| args.first())
            {
                Some(rosc::OscType::String(json)) => {
                    assert!(json.contains("\"key\":\"decode_thread\""), "{host}: {json}")
                }
                _ => panic!("{host}: no options schema published"),
            }
        }
        for addr in HOST_SPECIFIC {
            assert!(cli_state.remove(*addr).is_some(), "{addr} not published");
            embedded_state.remove(*addr);
        }
        let differing: std::collections::BTreeSet<_> = cli_state
            .keys()
            .chain(embedded_state.keys())
            .filter(|addr| cli_state.get(*addr) != embedded_state.get(*addr))
            .collect();
        assert!(
            differing.is_empty(),
            "the hosts' no-bridge states differ at {differing:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The CLI's run without a bridge publishes the config its run resolved, with
/// that run's handoff mark (mgth/Omniphony#967), not a second look at the
/// process's cached handoff.
#[cfg(test)]
mod no_bridge_handoff_tests {
    use super::*;
    use crate::cli::command::{Commands, ParsedCli};
    use std::sync::atomic::Ordering;

    /// A small grid, so the renderer builds fast, and a bridge that is not
    /// there, named by the config: a flag would be unsaved state of its own,
    /// and the unsaved marks checked below would prove nothing.
    const GRID: &str = "  bridge_path: /nonexistent/libnone_bridge.so\n  evaluation_cartesian_x_size: 9\n  evaluation_cartesian_y_size: 9\n  evaluation_cartesian_z_size: 5\n";

    /// No OSC server: the runtime must neither take a port from a live
    /// instance nor broadcast to one, even with `OMNIPHONY_OSC_PORT` set in
    /// the environment (which turns OSC on).
    const NO_OSC: &str = "--no-osc";

    /// The gain a Save from `control` writes, in dB, and its unsaved mark.
    fn saved_gain_and_mark(
        control: &std::sync::Arc<renderer::live_params::RendererControl>,
    ) -> (Option<f32>, bool) {
        let mut saved = renderer::config::Config::default();
        runtime_control::persist::store_live_into_config(control, None, &mut saved);
        (
            saved.render.and_then(|render| render.master_gain),
            control.config_dirty.load(Ordering::Relaxed),
        )
    }

    #[test]
    fn a_run_without_a_bridge_keeps_its_handoff_once_the_cache_is_gone() {
        let dir = renderer::test_support::TempDir::new("orender-cli-no-bridge-handoff");
        let config = dir.join("config.yaml");
        std::fs::write(&config, format!("render:\n{GRID}  master_gain: -3.0\n")).unwrap();
        std::fs::write(
            renderer::config::live_sidecar_path(&config),
            format!("render:\n{GRID}  master_gain: -9.0\n"),
        )
        .unwrap();
        let parsed = ParsedCli::parse_from([
            "orender",
            "--config",
            config.to_str().expect("utf-8 path"),
            "render",
            "--output-backend",
            "file",
            NO_OSC,
            "in.thd",
        ])
        .expect("parse render args");
        let Commands::Render(args) = &parsed.cli.command else {
            unreachable!("render subcommand")
        };
        let run = resolve_effective_decode_args(args, &parsed.cli, &parsed.render_sources(), None)
            .expect("resolved");
        assert!(run.live_restored, "the run read the handoff");
        // Gone from the process before the runtime is built: a Save or a
        // reload of another instance on the same path.
        renderer::config::clear_live_overlay_cache(&config);

        let host_config = host_config(&run).expect("a run's config");
        let (runtime, _controls) =
            crate::cli::sync_host::no_bridge_runtime(&host_config, "no bridge")
                .expect("CLI no-bridge runtime");
        assert_eq!(
            saved_gain_and_mark(&runtime.control()),
            (Some(-9.0), true),
            "the handed-over state this run runs, unsaved"
        );
    }

    /// A host config without a resolved config leaves the read to the host,
    /// which then runs the file and its handoff together, as `run` has the
    /// engine read them.
    #[test]
    fn a_host_config_without_a_resolved_config_reads_its_path() {
        let dir = renderer::test_support::TempDir::new("orender-cli-no-bridge-unresolved");
        let config = dir.join("config.yaml");
        std::fs::write(&config, format!("render:\n{GRID}  master_gain: -3.0\n")).unwrap();
        let parsed = ParsedCli::parse_from([
            "orender",
            "--config",
            config.to_str().expect("utf-8 path"),
            "render",
            "--output-backend",
            "file",
            NO_OSC,
            "in.thd",
        ])
        .expect("parse render args");
        let Commands::Render(args) = &parsed.cli.command else {
            unreachable!("render subcommand")
        };
        let run = resolve_effective_decode_args(args, &parsed.cli, &parsed.render_sources(), None)
            .expect("resolved");
        let mut host_config = host_config(&run).expect("a run's config");
        host_config.resolved_config = None;
        // Handed over after the run's own read.
        std::fs::write(
            renderer::config::live_sidecar_path(&config),
            format!("render:\n{GRID}  master_gain: -9.0\n"),
        )
        .unwrap();
        let (runtime, _controls) =
            crate::cli::sync_host::no_bridge_runtime(&host_config, "no bridge")
                .expect("CLI no-bridge runtime");
        let published = saved_gain_and_mark(&runtime.control());
        renderer::config::discard_live_sidecar(&config);
        assert_eq!(published, (Some(-9.0), true));
    }

    /// Checked before the run, taken for its config and built on: one read.
    #[test]
    fn a_run_reads_its_gain_table_file_once() {
        let dir = renderer::test_support::TempDir::new("orender-cli-table-reads");
        let studio = "render_backend: barycenter\nevaluation_grid: custom\n\
                      render_evaluation_mode: precomputed_cartesian\n\
                      evaluation_cartesian_x_size: 4\nevaluation_cartesian_y_size: 4\n\
                      evaluation_cartesian_z_size: 3\n";
        let tables = orender_engine::table_file::sample_tables(
            serde_yaml_ng::from_str(studio).unwrap(),
            None,
            Err(anyhow::anyhow!("no bridge")),
        )
        .expect("tables");
        let table = dir.join("room.vbap");
        std::fs::write(&table, tables.to_bytes().unwrap()).unwrap();
        let config = dir.join("config.yaml");
        std::fs::write(&config, format!("render:\n{GRID}")).unwrap();
        for forced in [None, Some("--vbap-table-config")] {
            let mut argv = vec!["orender", "--config", config.to_str().unwrap(), "render"];
            argv.extend(["--output-backend", "file", NO_OSC, "in.thd"]);
            argv.extend(["--vbap-table", table.to_str().unwrap()]);
            argv.extend(forced);
            let parsed = ParsedCli::parse_from(argv).expect("parse render args");
            let Commands::Render(args) = &parsed.cli.command else {
                unreachable!("render subcommand")
            };
            let read = renderer::gain_tables::files_read_by(|| {
                let ahead = check_table_file(args, &parsed.cli).expect("a file to use");
                let sources = parsed.render_sources();
                let run = resolve_effective_decode_args(args, &parsed.cli, &sources, ahead)
                    .expect("resolved");
                let host_config = host_config(&run).expect("a run's config");
                let (runtime, _controls) =
                    crate::cli::sync_host::no_bridge_runtime(&host_config, "no bridge")
                        .expect("CLI no-bridge runtime");
                let control = runtime.control();
                assert!(control.table_file().is_some());
                assert_eq!(control.file_config().is_some(), forced.is_some());
            });
            assert_eq!(read, 1, "{forced:?}");
        }
    }
}
