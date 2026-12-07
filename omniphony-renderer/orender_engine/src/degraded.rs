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
use renderer::config::Config;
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
    /// The config the host runs: the file, or the live handoff restored in
    /// its place, with the host's own overrides folded into its render
    /// section. Whole, because the profile published as running and the
    /// settings it runs are both read from it ([`seed_host_state`]): a
    /// render section passed apart from the name it belongs to is how a
    /// fallback came to advertise one profile over another's settings.
    pub config: Option<Config>,
    /// `config` came from a live handoff: what runs is unsaved.
    pub live_restored: bool,
    /// Renderer construction params, resolved from `config`'s render section
    /// by the host (the CLI folds its flags in).
    pub renderer_params: SpatialRendererParams,
    /// The host's explicit speaker layout file, if it has one.
    pub speaker_layout_path: Option<PathBuf>,
    /// `speaker_layout_path` is the host's own (an mpv option, a flag), not
    /// the link of the profile it starts on: a profile without a layout
    /// plays on it, also one that comes to run later.
    pub speaker_layout_from_host: bool,
    /// The bridge paths the host itself was asked for; the config's come from
    /// `config`. Recorded as the live `render.bridge_path(s)`, so a Save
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
    /// The embedded host's setup (liborender inside mpv) on a config it has
    /// in hand: renderer params straight from the config (this host has no
    /// flags) and the embedded monitoring cadence fallback.
    #[allow(clippy::too_many_arguments)]
    pub fn embedded(
        config_path: Option<PathBuf>,
        config: Option<Config>,
        live_restored: bool,
        speaker_layout_path: Option<PathBuf>,
        requested_bridge_paths: Vec<PathBuf>,
        sample_rate: u32,
        bridge_error: String,
        host_abi: Option<(u32, u32)>,
    ) -> Self {
        Self {
            renderer_params: SpatialRendererParams::from_render_config(
                config.as_ref().and_then(|config| config.render.as_ref()),
            ),
            config_path,
            config,
            live_restored,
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

    /// The embedded host's setup once `Engine::from_paths` has failed on
    /// `config_path`: the config is read here, after that attempt, as the
    /// engine read it ([`Config::load_or_default_with_live`]). The attempt
    /// consumed any live handoff first thing, whatever failed afterwards
    /// (the layout, the bridge), so this read returns that same handed-over
    /// state, or a newer one handed over since. A config the host read
    /// before negotiating the OSC port is not that state: the instance that
    /// yielded the port wrote its handoff in between.
    pub fn embedded_after_failed_start(
        config_path: Option<PathBuf>,
        speaker_layout_path: Option<PathBuf>,
        requested_bridge_paths: Vec<PathBuf>,
        sample_rate: u32,
        bridge_error: String,
        host_abi: Option<(u32, u32)>,
    ) -> Self {
        let (config, live_restored) = match config_path.as_deref() {
            Some(path) => {
                let (config, restored) = Config::load_or_default_with_live(path);
                (Some(config), restored)
            }
            None => (None, false),
        };
        Self::embedded(
            config_path,
            config,
            live_restored,
            speaker_layout_path,
            requested_bridge_paths,
            sample_rate,
            bridge_error,
            host_abi,
        )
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
        let render_cfg = setup
            .config
            .as_ref()
            .and_then(|config| config.render.as_ref());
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
        if let Some(layout) = host_layout {
            control.set_host_layout(layout);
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
                config: setup.config.as_ref(),
                live_restored: setup.live_restored,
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
    use renderer::config::RenderConfig;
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

    /// A config with a bridge that is not there, a small evaluation grid (the
    /// renderer builds in a debug test run in no time) and one seeded field.
    const CONFIG: &str = "render:
  bridge_path: /nonexistent/libconfig_bridge.so
  ramp_mode: sample
  evaluation_cartesian_x_size: 9
  evaluation_cartesian_y_size: 9
  evaluation_cartesian_z_size: 5
";

    fn temp_config(tag: &str) -> (PathBuf, Config) {
        let dir =
            std::env::temp_dir().join(format!("orender-no-bridge-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("config.yaml");
        std::fs::write(&path, CONFIG).expect("write config");
        let config = Config::load(&path).expect("parse config");
        assert!(config.render.is_some(), "render section");
        (path, config)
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
        let (path, config) = temp_config("host-layout");
        let file = path.with_file_name("five-one.yaml");
        let five_one = SpeakerLayout::preset("5.1").unwrap();
        std::fs::write(&file, serde_yaml_ng::to_string(&five_one).unwrap()).unwrap();
        for from_host in [true, false] {
            let mut setup = NoBridgeSetup::embedded(
                Some(path.clone()),
                Some(config.clone()),
                false,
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
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_embedded_setup_publishes_the_engine_state_and_the_bridge_error() {
        let (path, config) = temp_config("embedded");
        let runtime = NoBridgeRuntime::build(NoBridgeSetup::embedded(
            Some(path.clone()),
            Some(config),
            false,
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
        let (path, mut config) = temp_config("config-bridge");
        let layout = SpeakerLayout::preset("5.1").expect("preset layout");
        let speakers = layout.num_speakers();
        config
            .render
            .as_mut()
            .expect("render section")
            .current_layout = Some(layout);
        let runtime = NoBridgeRuntime::build(NoBridgeSetup::embedded(
            Some(path),
            Some(config),
            false,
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

    /// A directory of the test's own, removed when the test ends, passed or
    /// not, with whatever handoff is still cached for its config.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("orender-no-bridge-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }

        fn config(&self) -> PathBuf {
            self.0.join("config.yaml")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            renderer::config::discard_live_sidecar(&self.config());
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const GRID: &str = "evaluation_cartesian_x_size: 9\n  evaluation_cartesian_y_size: 9\n  evaluation_cartesian_z_size: 5\n";

    fn saved_source(path: &Path, profile: &str) -> Option<String> {
        Config::load(path)
            .expect("saved config")
            .profile_render(profile)
            .and_then(|render| render.binaural.as_ref())
            .and_then(|binaural| binaural.head_tracking.as_ref())
            .and_then(|tracking| tracking.source.clone())
    }

    /// The embedded host's sequence when its start makes another instance
    /// yield and then fails: the file has B active (Sony head tracking) and
    /// A on OSC, the host reads it to resolve OSC, the yielding instance
    /// hands over A with an unsaved change (Nx), the engine start consumes
    /// the handoff and fails, and the decoder-less fallback comes up. It
    /// runs A: name, settings and unsaved mark, and a Save writes the
    /// running source into A. Whatever fails the start, the bridge or
    /// (before it is even looked for) the layout.
    #[test]
    fn the_fallback_of_a_failed_start_runs_the_handed_over_state() {
        use renderer::binaural::HeadTrackingSource;
        for failure in ["bridge", "layout"] {
            let dir = TempDir::new(&format!("post-yield-{failure}"));
            let path = dir.config();
            std::fs::write(
                &path,
                format!(
                    "active_profile: b\nrender:\n  {GRID}  binaural:\n    head_tracking:\n      source: sony\nprofiles:\n  a:\n    binaural:\n      head_tracking:\n        source: osc\n"
                ),
            )
            .unwrap();
            // The host's read before it negotiates the port: B.
            let (before, restored) = Config::load_or_default_with_live(&path);
            assert_eq!(before.active_profile_name(), "b");
            assert!(!restored);
            // The instance that yields the port hands A over.
            let sidecar = renderer::config::live_sidecar_path(&path);
            std::fs::write(
                &sidecar,
                format!(
                    "active_profile: a\nrender:\n  {GRID}  binaural:\n    head_tracking:\n      source: nx\n"
                ),
            )
            .unwrap();
            // The start that fails, after it consumed the handoff.
            let layout = (failure == "layout").then(|| dir.0.join("missing-layout.yaml"));
            let bridges = [dir.0.join("missing_bridge.so")];
            let error =
                crate::Engine::from_paths(Some(&path), layout.as_deref(), &bridges, None, 48_000)
                    .err()
                    .unwrap_or_else(|| panic!("{failure}: the start fails"));
            let error = format!("{error:#}");
            assert_eq!(
                error.contains("missing-layout.yaml"),
                failure == "layout",
                "{failure}: {error}"
            );
            assert!(
                !sidecar.exists(),
                "{failure}: the start consumed the handoff"
            );

            let runtime = NoBridgeRuntime::build(NoBridgeSetup::embedded_after_failed_start(
                Some(path.clone()),
                layout,
                bridges.to_vec(),
                48_000,
                error,
                None,
            ))
            .expect("no-bridge runtime");
            let control = runtime.control();
            assert_eq!(control.running_profile().as_deref(), Some("a"), "{failure}");
            assert_eq!(control.profiles_info().names, ["a", "b"], "{failure}");
            assert_eq!(
                control.live.read().binaural.tracking.source,
                HeadTrackingSource::Nx,
                "{failure}: the handed-over profile's source"
            );
            assert!(
                control
                    .config_dirty
                    .load(std::sync::atomic::Ordering::Relaxed),
                "{failure}: a handed-over state is unsaved"
            );

            assert_eq!(
                saved_source(&path, "a").as_deref(),
                Some("osc"),
                "{failure}"
            );
            runtime_control::persist::save_live_config(&control, None).expect("save");
            assert_eq!(saved_source(&path, "a").as_deref(), Some("nx"), "{failure}");
            assert_eq!(
                saved_source(&path, "b").as_deref(),
                Some("sony"),
                "{failure}"
            );
        }
    }

    /// Without a handoff the same call runs the file as saved, clean.
    #[test]
    fn the_fallback_of_a_failed_start_without_a_handoff_runs_the_file() {
        use renderer::binaural::HeadTrackingSource;
        let dir = TempDir::new("no-yield");
        let path = dir.config();
        std::fs::write(
            &path,
            format!(
                "active_profile: b\nrender:\n  {GRID}  binaural:\n    head_tracking:\n      source: sony\nprofiles:\n  a: {{}}\n"
            ),
        )
        .unwrap();
        let runtime = NoBridgeRuntime::build(NoBridgeSetup::embedded_after_failed_start(
            Some(path),
            None,
            Vec::new(),
            48_000,
            "no bridge".into(),
            None,
        ))
        .expect("no-bridge runtime");
        let control = runtime.control();
        assert_eq!(control.running_profile().as_deref(), Some("b"));
        assert_eq!(
            control.live.read().binaural.tracking.source,
            HeadTrackingSource::Sony
        );
        assert!(
            !control
                .config_dirty
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    /// The runtime is built off the host's thread, some time after the host
    /// loaded its config: the handoff cached for the path may be another by
    /// then (a later start consumed a newer one) or gone (a Save). What the
    /// runtime runs and names is the config it was given, both ways.
    #[test]
    fn the_runtime_names_the_profile_of_the_config_it_was_given() {
        use renderer::binaural::HeadTrackingSource;
        let dir = TempDir::new("given-config");
        let path = dir.config();
        std::fs::write(
            &path,
            format!(
                "active_profile: b\nrender:\n  {GRID}  binaural:\n    head_tracking:\n      source: sony\nprofiles:\n  a:\n    binaural:\n      head_tracking:\n        source: osc\n"
            ),
        )
        .unwrap();
        let handoff = format!(
            "active_profile: a\nrender:\n  {GRID}  binaural:\n    head_tracking:\n      source: nx\n"
        );
        let sidecar = renderer::config::live_sidecar_path(&path);
        let build = |config: Config, restored: bool| {
            NoBridgeRuntime::build(NoBridgeSetup::embedded(
                Some(path.clone()),
                Some(config),
                restored,
                None,
                Vec::new(),
                48_000,
                "no bridge".into(),
                None,
            ))
            .expect("no-bridge runtime")
            .control()
        };
        let state = |control: &RendererControl| {
            (
                control.running_profile(),
                control.live.read().binaural.tracking.source,
                control
                    .config_dirty
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
        };

        // Loaded from the file; a handoff naming A is consumed afterwards.
        let (file, restored) = Config::load_or_default_with_live(&path);
        assert!(!restored);
        std::fs::write(&sidecar, &handoff).unwrap();
        assert!(Config::load_or_default_with_live(&path).1);
        assert_eq!(
            state(&build(file, false)),
            (Some("b".into()), HeadTrackingSource::Sony, false)
        );

        // Loaded from the handoff, which is forgotten afterwards.
        let (handed_over, restored) = Config::load_or_default_with_live(&path);
        assert!(restored);
        renderer::config::clear_live_overlay_cache(&path);
        assert_eq!(
            state(&build(handed_over, true)),
            (Some("a".into()), HeadTrackingSource::Nx, true)
        );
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
