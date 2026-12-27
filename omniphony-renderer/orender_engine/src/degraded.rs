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
    HostBuildOptions, HostStateSeed, build_spatial_renderer, seed_host_state,
};
use anyhow::{Result, anyhow};
use renderer::config::{Config, RenderConfig};
use renderer::live_params::RendererControl;
use renderer::spatial_renderer::SpatialRenderer;
use renderer::speaker_layout::SpeakerLayout;
use runtime_control::HostControlHandler;
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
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
    /// section. Whole, because the settings this runtime runs, its profiles
    /// view and its load status are all read from it ([`seed_host_state`]),
    /// never from a second look at the path.
    pub config: Option<Config>,
    /// `config` carries the unsaved state of a live handoff (a clean
    /// handoff, which only says which profile ran, does not): what runs is
    /// unsaved.
    pub live_restored: bool,
    /// What the host asks of the build beside `config`'s render section,
    /// which the renderer is built from (the CLI folds its flags into it).
    pub host_build: HostBuildOptions,
    /// The host's explicit speaker layout file, if it has one.
    pub speaker_layout_path: Option<PathBuf>,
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
            host_build: HostBuildOptions::default(),
            config_path,
            config,
            live_restored,
            speaker_layout_path,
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
    /// before negotiating the OSC port is not that state: an instance that
    /// yielded the port wrote its handoff in between (mgth/Omniphony#967).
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

    /// The render section of [`config`](Self::config).
    fn render_cfg(&self) -> Option<&RenderConfig> {
        self.config
            .as_ref()
            .and_then(|config| config.render.as_ref())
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
    pub fn build(mut setup: NoBridgeSetup) -> Result<Self> {
        if let Some(render) = setup.config.as_mut().and_then(|c| c.render.as_mut()) {
            crate::table_file::take_file_config_or_own(render, &Default::default());
        }
        let render_cfg = setup.render_cfg();
        let mut resolved = resolve_layout(setup.speaker_layout_path.as_deref(), render_cfg)?;
        // At the room's scale, a stand-in included.
        resolved.layout = crate::start_layout::fit_to_room(resolved.layout, render_cfg);
        let renderer = build_spatial_renderer(
            &setup.host_build,
            resolved.layout,
            setup.sample_rate,
            NO_BRIDGE_VBAP_DEFAULTS,
            NO_BRIDGE_PREFERRED_MODE,
            render_cfg,
        )?;

        let control = renderer.renderer_control();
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
        // Nothing is decoded, so there is no movement to redraw; what the
        // player can wait for is not what stops the option.
        control.set_object_curves_state(renderer::live_params::ObjectCurvesState::Idle);
        // What a real start refuses is noted: the layout shown in its place
        // is a stand-in, never saved nor handed over as the section's.
        if let Some(reason) = resolved.host_unavailable {
            control.set_host_layout_unavailable(reason);
        }
        control.set_layout_substitute(resolved.substitute);
        control.record_stand_in_room(render_cfg.is_some_and(|r| r.room_scale().is_some()));
        runtime_control::persist::record_file_config(
            &control,
            render_cfg,
            setup.live_restored,
            setup.speaker_layout_path.is_some(),
        );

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
        let mut sender = OscSender::listening_on(target, opts.bind)?;
        log::info!("OSC output enabled: {}:{}", opts.host, opts.port_out);
        if opts.metering {
            sender.set_default_metering(true);
        }
        sender.attach_renderer_control(self.renderer.renderer_control());
        if let Some(handler) = host_handler {
            sender.attach_host_handler(handler);
        }
        sender.set_remote_control(opts.remote_control);
        sender.start_listener(opts.port_in, request_yield)?;
        self.osc = Some(sender);
        Ok(())
    }

    /// [`OscSender::without_locality`] on this runtime's OSC server.
    pub fn without_locality(&mut self) {
        if let Some(osc) = self.osc.as_mut() {
            osc.without_locality();
        }
    }

    /// Hand the renderer and the OSC server over to a host that drives its
    /// own loop around them (the CLI's idle runtime).
    pub fn into_parts(self) -> (SpatialRenderer, Option<OscSender>) {
        (self.renderer, self.osc)
    }
}

/// The layout the no-bridge runtime starts on ([`resolve_layout`]), and what
/// it stands in for.
struct ResolvedLayout {
    layout: SpeakerLayout,
    /// Set when the layout shown is not the section's: the explicit file did
    /// not load and the section embeds no layout, so 7.1.4 stands in.
    substitute: Option<renderer::live_params::SubstituteLayout>,
    /// Why the host's own explicit file (not the section's `speaker_layout`
    /// link, which the command line passes the same way) did not load.
    host_unavailable: Option<String>,
}

/// The layout the real engine would start on: the host's explicit file, else
/// the section's. A file that does not load is logged and skipped rather than
/// fatal: this runtime exists to report the bridge error,
/// and the host's normal start reports the layout error once a bridge loads.
/// The 7.1.4 shown for a file that did not load over a section that embeds
/// no layout stands in for it (`SubstituteLayout`); a section's own layout
/// playing instead is that section's, saved as ever. Without an explicit
/// file, the section's layout is read as an embedded start reads it
/// ([`section_start_layout`]).
fn resolve_layout(
    explicit: Option<&Path>,
    render_cfg: Option<&RenderConfig>,
) -> Result<ResolvedLayout> {
    let mut failure = None;
    if let Some(path) = explicit {
        match SpeakerLayout::from_file(path) {
            Ok(layout) => {
                return Ok(ResolvedLayout {
                    layout,
                    substitute: None,
                    host_unavailable: None,
                });
            }
            Err(e) => {
                log::warn!(
                    "speaker layout '{}' did not load ({e:#}); the no-bridge runtime uses the configured layout",
                    path.display()
                );
                failure = Some(format!(
                    "speaker layout '{}' did not load: {e:#}",
                    path.display()
                ));
            }
        }
    }
    let link = render_cfg.and_then(|c| c.speaker_layout.clone());
    let host_unavailable = failure
        .clone()
        .filter(|_| explicit.map(Path::to_path_buf) != link);
    let (layout, substitute) = section_start_layout(render_cfg)?;
    // A section with no layout at all shows 7.1.4 in place of the host's
    // file; one that has a layout plays it, or stands in for its link.
    let bare = render_cfg.is_none_or(|c| c.current_layout.is_none() && c.speaker_layout.is_none());
    let substitute = substitute.or_else(|| {
        failure
            .filter(|_| bare)
            .map(|reason| renderer::live_params::SubstituteLayout { link: None, reason })
    });
    Ok(ResolvedLayout {
        layout,
        substitute,
        host_unavailable,
    })
}

/// The layout a section configures, for a host start without a layout file
/// of its own (the embedded host, mpv, passes none): its embedded layout,
/// else its `speaker_layout` link, else 7.1.4, as a profile switch reads a
/// section. A link that does not load is not fatal — the embedded host
/// comes up rather than not at all — and the 7.1.4 shown then stands in for
/// it (`SubstituteLayout`), so no Save writes it over the link.
pub(crate) fn section_start_layout(
    render_cfg: Option<&RenderConfig>,
) -> Result<(
    SpeakerLayout,
    Option<renderer::live_params::SubstituteLayout>,
)> {
    if let Some(layout) = render_cfg.and_then(|c| c.current_layout.clone()) {
        return Ok((layout, None));
    }
    if let Some(link) = render_cfg.and_then(|c| c.speaker_layout.clone()) {
        match SpeakerLayout::from_file(&link) {
            Ok(layout) => return Ok((layout, None)),
            Err(e) => {
                let reason = format!("speaker layout '{}' did not load: {e:#}", link.display());
                log::warn!("{reason}; 7.1.4 stands in for it, and is not saved in its place");
                return Ok((
                    SpeakerLayout::preset("7.1.4")?,
                    Some(renderer::live_params::SubstituteLayout {
                        link: Some(link),
                        reason,
                    }),
                ));
            }
        }
    }
    Ok((SpeakerLayout::preset("7.1.4")?, None))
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
    use renderer::test_support::TempDir;

    /// A config with a bridge that is not there, a small evaluation grid (the
    /// renderer builds in a debug test run in no time) and one seeded field.
    const CONFIG: &str = "render:
  bridge_path: /nonexistent/libconfig_bridge.so
  ramp_mode: sample
  evaluation_cartesian_x_size: 9
  evaluation_cartesian_y_size: 9
  evaluation_cartesian_z_size: 5
";

    /// [`CONFIG`] in a scratch directory of its own, removed when the returned
    /// guard is dropped.
    fn temp_config(tag: &str) -> (TempDir, PathBuf, RenderConfig) {
        let dir = TempDir::new(&format!("orender-no-bridge-{tag}"));
        let path = dir.join("config.yaml");
        std::fs::write(&path, CONFIG).expect("write config");
        let render_cfg = renderer::config::Config::load(&path)
            .expect("parse config")
            .render
            .expect("render section");
        (dir, path, render_cfg)
    }

    /// A config whose render section is `render_cfg`.
    fn config_of(render_cfg: RenderConfig) -> Config {
        Config {
            render: Some(render_cfg),
            ..Default::default()
        }
    }

    /// The embedded host's no-bridge runtime publishes what the engine would
    /// have: the bridge error, the bridge path it was asked for (so a Save
    /// from Studio keeps it), the config's path, status and seed, its cadence
    /// fallback and its ABI. The reporter this replaces published only the
    /// error, the ABI and the config path/status: a Save from it wrote an
    /// empty `render.bridge_path` and unseeded runtime state into the config.
    #[test]
    fn the_embedded_setup_publishes_the_engine_state_and_the_bridge_error() {
        let (_dir, path, render_cfg) = temp_config("embedded");
        let runtime = NoBridgeRuntime::build(NoBridgeSetup::embedded(
            Some(path.clone()),
            Some(config_of(render_cfg)),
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
        assert_eq!(control.object_curves_state().as_str(), "idle");
        assert!(!control.object_generator_listings().is_empty());
        assert!(runtime.into_parts().1.is_none(), "no OSC before start_osc");
    }

    /// Without a host override the config's bridge path is the one recorded,
    /// and a layout file that does not load does not keep the runtime down.
    #[test]
    fn the_config_bridge_path_and_layout_stand_in_for_the_host_s() {
        let (_dir, path, mut render_cfg) = temp_config("config-bridge");
        let layout = SpeakerLayout::preset("5.1").expect("preset layout");
        let speakers = layout.num_speakers();
        render_cfg.current_layout = Some(layout);
        let runtime = NoBridgeRuntime::build(NoBridgeSetup::embedded(
            Some(path),
            Some(config_of(render_cfg)),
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

/// The decoder-less runtime takes its settings, unsaved mark, load status and
/// profiles view from the one config its setup carries (mgth/Omniphony#967),
/// whatever the process's cached handoff says by the time it is built.
#[cfg(test)]
mod handoff_tests {
    use super::*;
    use renderer::test_support::TempDir;
    use std::sync::atomic::Ordering;

    /// A small grid, so the renderer builds fast, and a bridge that is not
    /// there, named by the config so that no host override is unsaved state.
    const GRID: &str = "  bridge_path: /nonexistent/libnone_bridge.so\n  evaluation_cartesian_x_size: 9\n  evaluation_cartesian_y_size: 9\n  evaluation_cartesian_z_size: 5\n";

    /// A config file at -3 dB in a scratch directory of its own.
    fn file_at_minus_3(tag: &str) -> (TempDir, PathBuf) {
        let dir = TempDir::new(&format!("orender-no-bridge-handoff-{tag}"));
        let path = dir.join("config.yaml");
        std::fs::write(&path, format!("render:\n{GRID}  master_gain: -3.0\n")).unwrap();
        (dir, path)
    }

    /// The live state another instance hands over for `path`: `gain_db`,
    /// unsaved.
    fn hand_over(path: &Path, gain_db: f32) {
        std::fs::write(
            renderer::config::live_sidecar_path(path),
            format!("render:\n{GRID}  master_gain: {gain_db:?}\n"),
        )
        .unwrap();
    }

    /// The gain a Save from `control` writes, in dB.
    fn saved_gain(control: &Arc<RendererControl>) -> Option<f32> {
        let mut saved = Config::default();
        runtime_control::persist::store_live_into_config(control, None, &mut saved);
        saved.render.and_then(|render| render.master_gain)
    }

    fn dirty(control: &RendererControl) -> bool {
        control.config_dirty.load(Ordering::Relaxed)
    }

    fn fallback_after_failed_start(path: &Path, layout: Option<&Path>) -> NoBridgeRuntime {
        let error = match crate::Engine::from_paths(Some(path), layout, &[], None, 48_000) {
            Ok(_) => panic!("the start was expected to fail"),
            Err(e) => format!("{e:#}"),
        };
        NoBridgeRuntime::build(NoBridgeSetup::embedded_after_failed_start(
            Some(path.to_path_buf()),
            layout.map(Path::to_path_buf),
            Vec::new(),
            48_000,
            error,
            None,
        ))
        .expect("no-bridge runtime")
    }

    /// A start that consumed a handoff and then failed, on the bridge or on
    /// the layout: the fallback's own read returns what that start consumed,
    /// and runs it, unsaved. (The yield before the start, which is what made
    /// the embedded host's earlier read stale, is the FFI test's:
    /// `the_fallback_after_a_yield_runs_the_handed_over_state`.)
    #[test]
    fn a_fallback_after_a_failed_start_runs_the_handed_over_state() {
        for kind in ["bridge", "layout"] {
            let (dir, path) = file_at_minus_3(kind);
            hand_over(&path, -9.0);
            let missing_layout = dir.join("missing-layout.yaml");
            let layout = (kind == "layout").then_some(missing_layout.as_path());
            let runtime = fallback_after_failed_start(&path, layout);
            let control = runtime.control();
            assert_eq!(
                saved_gain(&control),
                Some(-9.0),
                "{kind}: the handed-over gain"
            );
            assert!(dirty(&control), "{kind}: a handed-over state is unsaved");
            assert_eq!(control.config_status().as_deref(), Some("loaded"), "{kind}");
            renderer::config::discard_live_sidecar(&path);
        }
    }

    /// Without a handoff the fallback runs the file, saved.
    #[test]
    fn a_fallback_without_a_handoff_runs_the_file() {
        let (_dir, path) = file_at_minus_3("none");
        let runtime = fallback_after_failed_start(&path, None);
        let control = runtime.control();
        assert_eq!(saved_gain(&control), Some(-3.0));
        assert!(!dirty(&control), "nothing was handed over");
    }

    fn embedded(path: &Path, config: Config, live_restored: bool) -> NoBridgeRuntime {
        NoBridgeRuntime::build(NoBridgeSetup::embedded(
            Some(path.to_path_buf()),
            Some(config),
            live_restored,
            None,
            Vec::new(),
            48_000,
            "no bridge".to_string(),
            None,
        ))
        .expect("no-bridge runtime")
    }

    /// The handoff a setup carries is the one published, even once the
    /// process's cached copy is gone (a Save or a reload cleared it between
    /// the host's read and the build).
    #[test]
    fn a_handed_over_setup_stays_unsaved_once_the_cache_is_gone() {
        let (_dir, path) = file_at_minus_3("cache-gone");
        hand_over(&path, -9.0);
        let (config, restored) = Config::load_or_default_with_live(&path);
        assert!(restored, "the handoff was read");
        renderer::config::discard_live_sidecar(&path);
        let control = embedded(&path, config, restored).control();
        assert_eq!(saved_gain(&control), Some(-9.0));
        assert!(dirty(&control), "the state it runs is still unsaved");
    }

    /// A setup on the file is not marked unsaved, nor given another state's
    /// status, because the process holds a handoff for that path that the
    /// setup does not run.
    #[test]
    fn a_setup_on_the_file_ignores_a_handoff_it_does_not_run() {
        let (_dir, path) = file_at_minus_3("cache-other");
        let file = Config::load(&path).expect("the file");
        std::fs::write(
            renderer::config::live_sidecar_path(&path),
            format!("live_from_parse_error: true\nrender:\n{GRID}  master_gain: -12.0\n"),
        )
        .unwrap();
        let (_, restored) = Config::load_or_default_with_live(&path);
        assert!(restored, "a handoff is cached for the path");
        let control = embedded(&path, file, false).control();
        assert_eq!(saved_gain(&control), Some(-3.0));
        assert!(!dirty(&control), "the file's own state is saved");
        assert_eq!(control.config_status().as_deref(), Some("loaded"));
        renderer::config::discard_live_sidecar(&path);
    }

    /// A handed-over state that was its instance's parse-error fallback keeps
    /// `parse_error` (and with it the Save refusal), whatever the cache says.
    #[test]
    fn a_handed_over_parse_error_fallback_keeps_its_status() {
        let (_dir, path) = file_at_minus_3("parse-error");
        let config = Config {
            live_from_parse_error: true,
            ..Config::load(&path).expect("the file")
        };
        let control = embedded(&path, config, true).control();
        assert_eq!(control.config_status().as_deref(), Some("parse_error"));
    }

    /// The profiles view is the config's, as the engine publishes it, not
    /// a second read of the file.
    #[test]
    fn the_profiles_view_is_the_configs() {
        let (_dir, path) = file_at_minus_3("profiles");
        std::fs::write(
            &path,
            format!(
                "active_profile: film\nrender:\n{GRID}profiles:\n  film: {{}}\n  night: {{}}\n"
            ),
        )
        .unwrap();
        let config = Config {
            active_profile: Some("music".to_string()),
            ..Config::load(&path).expect("the file")
        };
        let control = embedded(&path, config, true).control();
        let info = control.profiles_info();
        assert_eq!(info.active, "music");
        assert!(info.names.iter().any(|name| name == "music"), "{info:?}");
    }

    /// A clean handoff restores its profile from the file's own section,
    /// which links its layout rather than embedding it: the runtime plays the
    /// linked layout, as a profile switch and the command line do, not the
    /// 7.1.4 preset (which a Save would then write over the link). A link
    /// that does not load still lets the runtime come up, on 7.1.4, marked
    /// as its stand-in.
    #[test]
    fn a_clean_handoff_of_a_linked_profile_plays_its_layout() {
        let (dir, path) = file_at_minus_3("linked");
        let linked = dir.join("five-one.yaml");
        let five_one = SpeakerLayout::preset_5_1().unwrap();
        five_one.save_to_file(&linked).unwrap();
        let grid_a: String = GRID.lines().map(|line| format!("  {line}\n")).collect();
        for (link, speakers) in [
            (linked.clone(), five_one.speakers.len()),
            (
                dir.join("missing.yaml"),
                SpeakerLayout::preset("7.1.4").unwrap().speakers.len(),
            ),
        ] {
            std::fs::write(
                &path,
                format!(
                    "active_profile: b\nrender:\n{GRID}profiles:\n  a:\n{grid_a}    \
                     speaker_layout: {}\n  b: {{}}\n",
                    link.display()
                ),
            )
            .unwrap();
            std::fs::write(
                renderer::config::live_sidecar_path(&path),
                "active_profile: a\nlive_saved: true\n",
            )
            .unwrap();
            let (config, restored) = Config::load_or_default_with_live(&path);
            assert!(!restored, "a clean handoff restores a saved state");
            assert_eq!(config.active_profile_name(), "a");
            let runtime = embedded(&path, config, restored);
            // A link that loads plays as the section's; one that does not
            // leaves 7.1.4 as its stand-in, never saved over the link.
            let substitute = runtime.control().layout_substitute();
            if link == linked {
                assert!(substitute.is_none(), "{substitute:?}");
            } else {
                assert_eq!(substitute.and_then(|s| s.link), Some(link.clone()));
            }
            let (renderer, _) = runtime.into_parts();
            assert_eq!(renderer.num_speakers(), speakers, "{}", link.display());
            renderer::config::clear_live_overlay_cache(&path);
        }
        assert_ne!(
            five_one.speakers.len(),
            SpeakerLayout::preset("7.1.4").unwrap().speakers.len()
        );
    }
}
