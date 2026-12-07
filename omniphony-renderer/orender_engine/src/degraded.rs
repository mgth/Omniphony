//! The "no bridge" runtime: a renderer with **no decoder**, kept up when the
//! decoder bridge can't be resolved or loaded so Studio can still register and
//! show *why* (a red banner from the live state's bridge error).
//!
//! Both hosts bring it up through [`NoBridgeRuntime`], so they publish the same
//! state; only the lifecycle around it is theirs:
//!
//! - the embedded host (liborender in mpv) returns NULL from `orender_create`,
//!   so mpv falls back to its own native decoder (audio keeps working), and
//!   keeps one of these alive process-globally until a real engine starts or
//!   the host exits. Nothing ever calls into it; it only serves OSC state.
//! - the CLI (`orender render`) takes the parts into its idle loop, with its
//!   host-audio controls attached, and waits for a reload with a working
//!   bridge, a quit, or a standby request.

use crate::channel_objects::ChannelObjectStages;
use crate::engine::OscOptions;
use crate::osc::OscSender;
use crate::renderer_build::{
    HostStateSeed, SpatialRendererParams, build_spatial_renderer, seed_host_state,
};
use anyhow::{Result, anyhow};
use renderer::config::RenderConfig;
use renderer::live_params::RendererControl;
use renderer::spatial_renderer::SpatialRenderer;
use runtime_control::HostControlHandler;
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

/// What a host without a bridge builds its renderer against, in place of the
/// bridge's own declarations. The renderer never decodes or renders through
/// it; the grid only has to be valid for `build_spatial_renderer` to succeed
/// and the coordinate format for the OSC state to be coherent.
pub const NO_BRIDGE_VBAP_DEFAULTS: bridge_api::RVbapCartesianDefaults =
    bridge_api::RVbapCartesianDefaults::BALANCED;
/// See [`NO_BRIDGE_VBAP_DEFAULTS`].
pub const NO_BRIDGE_PREFERRED_MODE: bridge_api::RVbapTableMode =
    bridge_api::RVbapTableMode::Cartesian;
/// See [`NO_BRIDGE_VBAP_DEFAULTS`].
pub const NO_BRIDGE_COORDINATE_FORMAT: bridge_api::RCoordinateFormat =
    bridge_api::RCoordinateFormat::Cartesian;

/// Everything a host resolved for its normal start that still applies without
/// a decoder. Owned, so a host can build the runtime off its own thread
/// (liborender does: mpv falls back without waiting for the VBAP table).
pub struct NoBridgeSetup {
    /// The config file the host runs on (About, profiles, Save).
    pub config_path: Option<PathBuf>,
    /// The render section the host resolved: the file with any live-handoff
    /// sidecar, plus the host's own overrides.
    pub render_cfg: Option<RenderConfig>,
    /// Renderer construction params, resolved from `render_cfg` by the host
    /// (the CLI folds its flags in).
    pub renderer_params: SpatialRendererParams,
    /// The host's explicit speaker layout file, if it has one.
    pub speaker_layout_path: Option<PathBuf>,
    /// `speaker_layout_path` is the host's own (an mpv option, a flag), not
    /// the link of the profile it starts on: a profile without a layout
    /// plays on it, also one that comes to run later.
    pub speaker_layout_from_host: bool,
    /// The bridge paths the host itself was asked for; the config's come from
    /// `render_cfg`. Recorded as the live `render.bridge_path(s)`, so a Save
    /// from Studio keeps them instead of erasing them.
    pub requested_bridge_paths: Vec<PathBuf>,
    pub sample_rate: u32,
    /// The host's monitoring cadence fallback, meter then diag, in Hz.
    pub cadence_defaults_hz: (f32, f32),
    /// Why there is no bridge: the full load error, published shortened
    /// ([`summarize_bridge_error`]).
    pub bridge_error: String,
    /// The FFI shim's C-ABI pair when the host is liborender (`None` for
    /// Rust-linked hosts), mirrored so About stays complete.
    pub host_abi: Option<(u32, u32)>,
}

impl NoBridgeSetup {
    /// The embedded host's setup (liborender inside mpv): the inputs it gave
    /// `Engine::from_paths`, renderer params straight from the config (this
    /// host has no flags) and the embedded monitoring cadence fallback.
    pub fn embedded(
        config_path: Option<PathBuf>,
        render_cfg: Option<RenderConfig>,
        speaker_layout_path: Option<PathBuf>,
        requested_bridge_paths: Vec<PathBuf>,
        sample_rate: u32,
        bridge_error: String,
        host_abi: Option<(u32, u32)>,
    ) -> Self {
        Self {
            renderer_params: SpatialRendererParams::from_render_config(render_cfg.as_ref()),
            config_path,
            render_cfg,
            speaker_layout_path,
            speaker_layout_from_host: true,
            requested_bridge_paths,
            sample_rate,
            cadence_defaults_hz: (
                crate::engine::EMBEDDED_METER_RATE_HZ,
                crate::engine::EMBEDDED_DIAG_RATE_HZ,
            ),
            bridge_error,
            host_abi,
        }
    }
}

/// A decoder-less renderer publishing a host's live state and the bridge
/// error, plus (once [`start_osc`](Self::start_osc) ran) the OSC server that
/// serves it. Dropping it shuts the OSC server down.
pub struct NoBridgeRuntime {
    // Declared first so it drops first: the listener stops before the control
    // it reads from goes away.
    osc: Option<OscSender>,
    renderer: SpatialRenderer,
}

impl NoBridgeRuntime {
    /// Build the renderer and publish the state: the layout the real engine
    /// would use, the channel-object catalogues, the host state
    /// ([`seed_host_state`]) and the bridge error. No OSC yet: a host attaches
    /// its own controls to [`control`](Self::control) first.
    pub fn build(setup: NoBridgeSetup) -> Result<Self> {
        let render_cfg = setup.render_cfg.as_ref();
        // As the real engine starts (`layout_choice`), a file that does not
        // load skipped rather than fatal: this runtime exists to report the
        // bridge error, and the host's normal start reports the layout error
        // once a bridge loads.
        let path = setup.speaker_layout_path.as_deref();
        let from_host = setup.speaker_layout_from_host;
        let host_layout = crate::layout_choice::host_layout_from_path(path, from_host, true)?;
        let layout = crate::layout_choice::resolve_layout(
            crate::layout_choice::start_section(render_cfg, path, from_host).as_ref(),
            host_layout.as_ref(),
            crate::layout_choice::LayoutChoice::Start,
            true,
        )?;
        let renderer = build_spatial_renderer(
            &setup.renderer_params,
            layout,
            setup.sample_rate,
            NO_BRIDGE_VBAP_DEFAULTS,
            NO_BRIDGE_PREFERRED_MODE,
            render_cfg,
        )?;

        let control = renderer.renderer_control();
        // The host's own layout: it wins at a reload, and a profile without
        // one plays on it.
        // Its file is kept even when it did not load at this start: a reload,
        // a switch or a resume tries it again.
        if let Some(path) = path.filter(|_| from_host) {
            control.set_host_layout(path.to_path_buf(), host_layout);
        }
        // No bridge hint: the grid is not migrated here, and a save keeps the
        // file's grid keys for the next start with a bridge.
        control.keep_grid_as_loaded();
        // The generator catalogue, the phantom-extraction schema and the
        // fixed-channel catalogue, as a decoding host publishes them.
        ChannelObjectStages::new().publish_static_state(&control);
        seed_host_state(
            &control,
            &HostStateSeed {
                config_path: setup.config_path.as_deref(),
                render_cfg,
                requested_bridge_paths: &setup.requested_bridge_paths,
                cadence_defaults_hz: setup.cadence_defaults_hz,
            },
        );
        if let Some((major, minor)) = setup.host_abi {
            control.set_host_abi(major, minor);
        }
        control.set_bridge_error(Some(summarize_bridge_error(&setup.bridge_error)));

        Ok(Self {
            osc: None,
            renderer,
        })
    }

    /// The renderer's live control, for the host's own additions before
    /// [`start_osc`](Self::start_osc).
    pub fn control(&self) -> Arc<RendererControl> {
        self.renderer.renderer_control()
    }

    /// Start the OSC server on the renderer's control, with the host's own
    /// control handler if it has one (the CLI's audio output/input).
    /// `request_yield`: whether to ask a local holder of the port to yield — a
    /// host that runs only to show a banner must not evict a healthy standby.
    pub fn start_osc(
        &mut self,
        opts: &OscOptions,
        host_handler: Option<Arc<dyn HostControlHandler>>,
        request_yield: bool,
    ) -> Result<()> {
        let target = SocketAddrV4::from_str(&format!("{}:{}", opts.host, opts.port_out))
            .map_err(|e| anyhow!("invalid OSC target {}:{}: {e}", opts.host, opts.port_out))?;
        let mut sender = OscSender::new(target)?;
        log::info!("OSC output enabled: {}:{}", opts.host, opts.port_out);
        if opts.metering {
            sender.set_default_metering(true);
        }
        sender.attach_renderer_control(self.renderer.renderer_control());
        if let Some(handler) = host_handler {
            sender.attach_host_handler(handler);
        }
        sender.start_listener(opts.port_in, request_yield)?;
        self.osc = Some(sender);
        Ok(())
    }

    /// Hand the renderer and the OSC server over to a host that drives its
    /// own loop around them (the CLI's idle runtime).
    pub fn into_parts(self) -> (SpatialRenderer, Option<OscSender>) {
        (self.renderer, self.osc)
    }
}

/// Upper bound of the bridge error text carried in the live state. abi_stable
/// reports a layout mismatch with every type layout it compared — 150 KB for a
/// bridge built against another `bridge_api` — which no UI shows and which
/// alone overflows a UDP datagram. The published text keeps the first line and
/// the verdicts (`Error:` lines with their expected/found values); the full
/// report stays in the log.
const BRIDGE_ERROR_MAX_BYTES: usize = 2048;

/// Shorten a bridge load error to what a UI can show (see
/// `BRIDGE_ERROR_MAX_BYTES`); a short error passes through unchanged.
pub fn summarize_bridge_error(text: &str) -> String {
    summarize_bridge_error_within(text, BRIDGE_ERROR_MAX_BYTES)
}

/// [`summarize_bridge_error`] within `max_bytes` (plus its one-line
/// trailer naming the full report's size).
pub fn summarize_bridge_error_within(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut out = text.lines().next().unwrap_or("").trim_end().to_string();
    truncate_at_char_boundary(&mut out, max_bytes / 2);

    // abi_stable's verdicts: an `Error:` line, then `Expected:` / `Found:`
    // labels each followed by an indented value (possibly several lines),
    // up to a blank line. Flatten each verdict on one line, keep each once.
    let mut verdicts: Vec<String> = Vec::new();
    let mut lines = text.lines().map(str::trim).peekable();
    while let Some(line) = lines.next() {
        if !line.starts_with("Error:") {
            continue;
        }
        let mut verdict = line.to_string();
        while let Some(next) = lines.peek().copied() {
            // A verdict ends at a blank line, the next verdict, or the
            // "N error(s) inside" tally that closes a nested layout.
            if next.is_empty() || next.starts_with("Error:") || next.contains("error(s)") {
                break;
            }
            lines.next();
            verdict.push(' ');
            match next.strip_suffix(':') {
                Some(label) => verdict.push_str(&label.to_lowercase()),
                None => verdict.push_str(next),
            }
        }
        if !verdicts.contains(&verdict) {
            verdicts.push(verdict);
        }
    }
    let trailer = format!(
        "\n(full report: {} bytes, see the renderer log)",
        text.len()
    );
    for verdict in verdicts {
        if out.len() + 1 + verdict.len() + trailer.len() > max_bytes {
            break;
        }
        out.push('\n');
        out.push_str(&verdict);
    }
    out.push_str(&trailer);
    out
}

fn truncate_at_char_boundary(s: &mut String, max: usize) {
    if s.len() <= max {
        return;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

#[cfg(test)]
mod tests {
    use super::*;
    use renderer::speaker_layout::SpeakerLayout;
    use std::path::Path;

    /// The layout a start plays on, whichever it is (the host's file, the
    /// config's own, 7.1.4), has the radius the room in metres stands for.
    #[test]
    fn the_start_layout_fits_the_room_in_metres() {
        let dir = std::env::temp_dir().join(format!("orender-start-room-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("layout.yaml");
        let mut one_metre = SpeakerLayout::preset("5.1").unwrap();
        one_metre.radius_m = 1.0;
        one_metre.save_to_file(&file).unwrap();
        let mut render = RenderConfig {
            room_width_m: Some(8.0),
            ..Default::default()
        };
        let radius = |path: Option<&Path>, render: Option<&RenderConfig>| {
            let section = crate::layout_choice::start_section(render, path, true);
            let host = crate::layout_choice::host_layout_from_path(path, true, true).unwrap();
            crate::layout_choice::resolve_layout(
                section.as_ref(),
                host.as_ref(),
                crate::layout_choice::LayoutChoice::Start,
                true,
            )
            .unwrap()
            .radius_m
        };
        assert_eq!(radius(Some(&file), Some(&render)), 4.0);
        assert_eq!(radius(None, Some(&render)), 4.0);
        render.current_layout = Some(one_metre.clone());
        assert_eq!(radius(None, Some(&render)), 4.0);
        // No room in metres: the layout's own.
        assert_eq!(radius(Some(&file), None), 1.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same for a room kept in ratios with its scale stored
    /// (`room_scale_m`): a start plays it at that scale on 7.1.4, the
    /// host's file, a link, a link with an embedded layout behind it, and
    /// the embedded layout.
    #[test]
    fn the_start_layout_fits_the_stored_room_scale() {
        let dir = std::env::temp_dir().join(format!("orender-start-scale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("layout.yaml");
        let mut one_metre = SpeakerLayout::preset("5.1").unwrap();
        one_metre.radius_m = 1.0;
        one_metre.save_to_file(&file).unwrap();
        // `(path, from_host)`: the path a start was given, the host's own
        // or the profile's link merged into the same argument.
        let radius = |render: &RenderConfig, path: Option<(&Path, bool)>| {
            let (path, from_host) = path.map_or((None, false), |(p, h)| (Some(p), h));
            let section = crate::layout_choice::start_section(Some(render), path, from_host);
            let host = crate::layout_choice::host_layout_from_path(path, from_host, true).unwrap();
            crate::layout_choice::resolve_layout(
                section.as_ref(),
                host.as_ref(),
                crate::layout_choice::LayoutChoice::Start,
                true,
            )
            .unwrap()
            .radius_m
        };
        let mut render = RenderConfig {
            room_ratio: Some("2,3,1".into()),
            room_scale_m: Some(4.0),
            ..Default::default()
        };
        assert_eq!(radius(&render, None), 4.0, "implicit");
        assert_eq!(radius(&render, Some((&file, true))), 4.0, "host");
        assert_eq!(radius(&render, Some((&file, false))), 4.0, "link");
        render.current_layout = Some(one_metre.clone());
        assert_eq!(radius(&render, Some((&file, false))), 4.0, "restored link");
        assert_eq!(radius(&render, None), 4.0, "embedded");
        // No stored scale: each layout's own radius, as before.
        render.room_scale_m = None;
        assert_eq!(radius(&render, Some((&file, true))), 1.0);
        assert_eq!(
            radius(&RenderConfig::default(), None),
            SpeakerLayout::preset("7.1.4").unwrap().radius_m
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cold start on a saved mono or stereo layout plays it, not the
    /// next layout: one or two speakers are a layout (the degenerate
    /// panner); only one without a speaker is skipped.
    #[test]
    fn a_cold_start_plays_a_saved_mono_or_stereo_layout() {
        for speakers in [1, 2, 0] {
            let (path, mut render_cfg) = temp_config(&format!("small-start-{speakers}"));
            let mut small = SpeakerLayout::preset("7.1.4").unwrap();
            small.speakers.truncate(speakers);
            render_cfg.current_layout = Some(small);
            let setup = NoBridgeSetup::embedded(
                Some(path.clone()),
                Some(render_cfg),
                None,
                Vec::new(),
                48_000,
                String::new(),
                None,
            );
            let runtime = NoBridgeRuntime::build(setup).expect("no-bridge runtime");
            let expected = if speakers == 0 {
                SpeakerLayout::preset("7.1.4").unwrap().speakers.len()
            } else {
                speakers
            };
            assert_eq!(
                runtime.control().editable_layout().speakers.len(),
                expected,
                "{speakers}"
            );
            assert_eq!(
                runtime.control().active_layout().speakers.len(),
                expected,
                "{speakers}: active"
            );
        }
    }

    /// A config with a bridge that is not there, a small evaluation grid (the
    /// renderer builds in a debug test run in no time) and one seeded field.
    const CONFIG: &str = "render:
  bridge_path: /nonexistent/libconfig_bridge.so
  ramp_mode: sample
  evaluation_cartesian_x_size: 9
  evaluation_cartesian_y_size: 9
  evaluation_cartesian_z_size: 5
";

    fn temp_config(tag: &str) -> (PathBuf, RenderConfig) {
        let dir =
            std::env::temp_dir().join(format!("orender-no-bridge-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("config.yaml");
        std::fs::write(&path, CONFIG).expect("write config");
        let render_cfg = renderer::config::Config::load(&path)
            .expect("parse config")
            .render
            .expect("render section");
        (path, render_cfg)
    }

    /// The embedded host's no-bridge runtime publishes what the engine would
    /// have: the bridge error, the bridge path it was asked for (so a Save
    /// from Studio keeps it), the config's path, status and seed, its cadence
    /// fallback and its ABI. The reporter this replaces published only the
    /// error, the ABI and the config path/status: a Save from it wrote an
    /// empty `render.bridge_path` and unseeded runtime state into the config.
    /// A layout the host gives is the host's; the link of the profile it
    /// starts on is not, but plays at the start, as the profile's own.
    #[test]
    fn only_the_hosts_own_layout_is_the_host_layout() {
        let (path, render_cfg) = temp_config("host-layout");
        let file = path.with_file_name("five-one.yaml");
        let five_one = SpeakerLayout::preset("5.1").unwrap();
        std::fs::write(&file, serde_yaml_ng::to_string(&five_one).unwrap()).unwrap();
        for from_host in [true, false] {
            let mut setup = NoBridgeSetup::embedded(
                Some(path.clone()),
                Some(render_cfg.clone()),
                Some(file.clone()),
                Vec::new(),
                48_000,
                String::new(),
                None,
            );
            setup.speaker_layout_from_host = from_host;
            let runtime = NoBridgeRuntime::build(setup).expect("no-bridge runtime");
            let host = runtime.control().host_layout();
            assert_eq!(
                host.map(|l| l.speaker_names().len()),
                from_host.then(|| five_one.speaker_names().len()),
                "from host: {from_host}"
            );
            assert_eq!(
                runtime.control().editable_layout().speaker_names(),
                five_one.speaker_names(),
                "from host: {from_host}"
            );
        }
        // The host's file missing at this start: the runtime plays the
        // configured layout, and keeps the file to try again, so that once
        // it is back a reload, a switch or a resume plays it.
        let missing = path.with_file_name("seven-one.yaml");
        let mut setup = NoBridgeSetup::embedded(
            Some(path.clone()),
            Some(render_cfg.clone()),
            Some(missing.clone()),
            Vec::new(),
            48_000,
            String::new(),
            None,
        );
        setup.speaker_layout_from_host = true;
        let runtime = NoBridgeRuntime::build(setup).expect("no-bridge runtime");
        assert!(runtime.control().host_layout().is_none());
        let seven_one = SpeakerLayout::preset("7.1").unwrap();
        seven_one.save_to_file(&missing).unwrap();
        assert_eq!(
            runtime
                .control()
                .host_layout()
                .map(|l| l.speaker_names().len()),
            Some(seven_one.speaker_names().len())
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_embedded_setup_publishes_the_engine_state_and_the_bridge_error() {
        let (path, render_cfg) = temp_config("embedded");
        let runtime = NoBridgeRuntime::build(NoBridgeSetup::embedded(
            Some(path.clone()),
            Some(render_cfg),
            None,
            vec![PathBuf::from("/nonexistent/libhost_bridge.so")],
            44_100,
            "bridge path '/nonexistent/libhost_bridge.so' does not exist".to_string(),
            Some((0, 7)),
        ))
        .expect("no-bridge runtime");
        let control = runtime.control();

        assert_eq!(
            control.bridge_error().as_deref(),
            Some("bridge path '/nonexistent/libhost_bridge.so' does not exist")
        );
        assert_eq!(
            control.bridge_paths(),
            [PathBuf::from("/nonexistent/libhost_bridge.so")]
        );
        assert_eq!(control.config_path(), Some(path));
        assert_eq!(control.config_status().as_deref(), Some("loaded"));
        assert_eq!(control.host_abi(), Some((0, 7)));
        assert_eq!(
            control.live.read().options.ramp_mode,
            renderer::live_params::RampMode::Sample
        );
        assert_eq!(
            control.meter_rate_hz(),
            crate::engine::EMBEDDED_METER_RATE_HZ
        );
        assert!(!control.object_generator_listings().is_empty());
        assert!(runtime.into_parts().1.is_none(), "no OSC before start_osc");
    }

    /// Without a host override the config's bridge path is the one recorded,
    /// and a layout file that does not load does not keep the runtime down.
    #[test]
    fn the_config_bridge_path_and_layout_stand_in_for_the_host_s() {
        let (path, mut render_cfg) = temp_config("config-bridge");
        let layout = SpeakerLayout::preset("5.1").expect("preset layout");
        let speakers = layout.num_speakers();
        render_cfg.current_layout = Some(layout);
        let runtime = NoBridgeRuntime::build(NoBridgeSetup::embedded(
            Some(path),
            Some(render_cfg),
            Some(PathBuf::from("/nonexistent/layout.yaml")),
            Vec::new(),
            48_000,
            "no bridge".to_string(),
            None,
        ))
        .expect("no-bridge runtime");
        let control = runtime.control();
        assert_eq!(
            control.bridge_paths(),
            [PathBuf::from("/nonexistent/libconfig_bridge.so")]
        );
        assert_eq!(control.editable_layout().num_speakers(), speakers);
        assert_eq!(control.host_abi(), None);
    }

    #[test]
    fn a_short_bridge_error_is_published_verbatim() {
        let text = "Failed to load bridge plugin from /x/libfoo.so: file not found";
        assert_eq!(summarize_bridge_error(text), text);
    }

    #[test]
    fn a_layout_mismatch_report_keeps_its_first_line_and_distinct_verdicts() {
        let mut text = String::from("Failed to load bridge plugin from /x/libfoo.so: \n");
        let layout_noise = "Compared <this>:\n    --- Type Layout ---\n    type:PrefixRef<'a, BridgeLib>\n    size:8 align:8\n    data:\n        Struct with Fields:\n\n";
        for _ in 0..200 {
            text.push_str(layout_noise);
            text.push_str(
                "Error:incompatible package versions\nExpected:\n    0.3.0\nFound:\n    0.4.0\n\n",
            );
        }
        text.push_str(
            "Error:unexpected variant\nExpected:\n    \"Unknown\"\nFound:\n    \"Lh\"\n1 error(s)inside:\n\n",
        );
        assert!(text.len() > 20 * BRIDGE_ERROR_MAX_BYTES);

        let summary = summarize_bridge_error(&text);
        assert!(summary.len() <= BRIDGE_ERROR_MAX_BYTES, "{}", summary.len());
        assert!(summary.starts_with("Failed to load bridge plugin from /x/libfoo.so:"));
        assert_eq!(
            summary
                .matches("Error:incompatible package versions expected 0.3.0 found 0.4.0")
                .count(),
            1
        );
        assert!(summary.contains("Error:unexpected variant expected \"Unknown\" found \"Lh\""));
        assert!(!summary.contains("error(s)"));
        assert!(summary.contains(&format!("full report: {} bytes", text.len())));
        assert!(!summary.contains("Type Layout"));
    }

    #[test]
    fn a_long_error_without_verdicts_is_still_bounded() {
        let text = format!(
            "Failed to load bridge plugin from /x/libfoo.so: {}",
            "y".repeat(10_000)
        );
        let summary = summarize_bridge_error(&text);
        assert!(summary.len() <= BRIDGE_ERROR_MAX_BYTES);
        assert!(summary.starts_with("Failed to load bridge plugin"));
        assert!(summary.ends_with("see the renderer log)"));
    }
}
