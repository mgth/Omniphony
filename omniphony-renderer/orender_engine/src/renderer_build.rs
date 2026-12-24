//! Construction of a [`SpatialRenderer`] from a render section.
//!
//! Both the `orender` CLI and `orender_ffi` build the renderer through this one
//! function so that, given the same render section, they produce an identical
//! renderer (and therefore bit-identical audio). The CLI writes its explicit
//! flags into the section first; what is not a setting of the section (the
//! CLI's debug switches) is a [`HostBuildOptions`].

use anyhow::{Result, anyhow};
use bridge_api::{RVbapCartesianDefaults, RVbapTableMode};
use renderer::config::RenderConfig;
use renderer::evaluation_grid::EvaluationGrid;
use renderer::gain_tables::TableFile;
use renderer::live_params::{PreferredEvaluationMode, RendererControl};
use renderer::spatial_renderer::{RendererBuild, SpatialRenderer};
use renderer::spatial_vbap::DistanceModel;
use renderer::speaker_layout::SpeakerLayout;
use std::str::FromStr;
use std::sync::Arc;

/// Room proportions (`width,length,height`) when neither the config nor a flag
/// sets `room_ratio`. Shared by the config resolution below and the CLI's
/// `--room-ratio` default so the two cannot drift; declared with the rest of
/// the room's config reading in `renderer::config_fields::room`.
pub const DEFAULT_ROOM_RATIO: &str = renderer::config_fields::room::DEFAULT_RATIO;

/// What a host asks of a build beside its render section: the CLI's
/// switches that the build reads apart from the section. The embedded
/// engine and liborender take the default.
#[derive(Debug, Clone, Default)]
pub struct HostBuildOptions {
    /// Log every object's position.
    pub log_object_positions: bool,
}

/// Build a fully-configured [`SpatialRenderer`] from a render section (`None`:
/// the built-in defaults) and the bridge's suggested defaults: constructed
/// from the live settings the option registry reads in the section
/// ([`construct`]), then seeded with what needs the renderer's control (the
/// backend, the plugin settings), and rebuilt if that seed asks for it.
pub fn build_spatial_renderer(
    host: &HostBuildOptions,
    layout: SpeakerLayout,
    sample_rate: u32,
    vbap_cartesian_defaults: RVbapCartesianDefaults,
    preferred_evaluation_mode: RVbapTableMode,
    render_cfg: Option<&RenderConfig>,
) -> Result<SpatialRenderer> {
    let renderer = construct(
        host,
        layout,
        sample_rate,
        EvaluationGrid::from_hint(vbap_cartesian_defaults, preferred_evaluation_mode),
        preferred_evaluation_mode,
        render_cfg,
    )?;
    let control = renderer.renderer_control();
    seed_table_file(&control, render_cfg);
    if seed_control_from_render_config(&control, render_cfg) {
        if let Some(plan) = control.prepare_topology_rebuild() {
            let topology = plan.build_topology()?;
            control.publish_topology(topology);
        }
    }
    Ok(renderer)
}

/// The renderer of a render section before the seed of its control
/// ([`seed_control_from_render_config`]), the backends of this host
/// registered: its first topology is a VBAP one, on every other registry
/// setting that shapes it, as the rows read them. The backends' own
/// parameters (`backend_params`) are the control's, and wait for that seed
/// ([`renderer::options::construction_live_params`]). There is no other
/// reading of the section: a stale or out-of-range value builds what the live
/// state says.
///
/// A malformed section ([`check_render_config`]) is refused. The grid is the
/// bridge's `hint` or the section's own; a host settles the section against
/// that hint first ([`renderer::evaluation_grid::settle_config`]).
fn construct(
    host: &HostBuildOptions,
    layout: SpeakerLayout,
    sample_rate: u32,
    hint: EvaluationGrid,
    preferred_evaluation_mode: RVbapTableMode,
    render_cfg: Option<&RenderConfig>,
) -> Result<SpatialRenderer> {
    let defaults = RenderConfig::default();
    let render = render_cfg.unwrap_or(&defaults);
    check_render_config(render)?;
    let live = renderer::options::construction_live_params(&layout, render, hint);

    log::info!(
        "VBAP allow_negative_z: {}",
        live.evaluation.allow_negative_z
    );
    log::info!(
        "Speaker layout: {} speakers ({})",
        layout.num_speakers(),
        layout.speaker_names().join(", ")
    );
    let start_time = std::time::Instant::now();
    let renderer = SpatialRenderer::from_live(
        RendererBuild {
            speaker_layout: layout,
            sample_rate,
            preferred_evaluation_mode: match preferred_evaluation_mode {
                RVbapTableMode::Polar => PreferredEvaluationMode::PrecomputedPolar,
                RVbapTableMode::Cartesian => PreferredEvaluationMode::PrecomputedCartesian,
            },
            log_object_positions: host.log_object_positions,
        },
        live,
    )?;
    // No gain table yet: the speaker stage samples one per crossover band
    // on the first frame, once the config seed has landed.
    log::info!(
        "Spatial renderer built in {:.2}s",
        start_time.elapsed().as_secs_f64()
    );
    log::info!("VBAP spatial rendering enabled");

    let control = renderer.renderer_control();
    // The hint the grid was read against, taken as the one in force.
    control.seed_bridge_grid(hint);
    // The demonstration backend (`backend_id = "example"`), only in builds
    // made with the `example-backend` feature.
    #[cfg(feature = "example-backend")]
    control.register_backend(Box::new(example_backend::ExampleFactory));
    // User-scriptable (Lua) backend; selecting `backend_id = "script"` routes
    // a rebuild through it, reading its `.lua` path from the param store.
    #[cfg(feature = "script-backend")]
    control.register_backend(Box::new(script_backend::ScriptFactory));
    #[cfg(not(feature = "script-backend"))]
    control.declare_absent_backend(
        "script",
        "the Lua script backend, left out: no `script-backend` feature",
    );
    Ok(renderer)
}

/// Read the gain table file a render config names (`vbap_table`) onto the
/// control, for the band builds to take their tables from; without the key
/// they sample them all.
///
/// A file that cannot be used does not stop the host, which may be a player
/// in the middle of a film: the tables are computed, as without it. `orender
/// render --vbap-table` checks its file before it gets here.
pub(crate) fn seed_table_file(control: &RendererControl, render_cfg: Option<&RenderConfig>) {
    let path = render_cfg.and_then(|render| render.vbap_table.as_deref());
    let file = path.and_then(|path| match TableFile::read(path) {
        Ok(file) => {
            log::info!("{}: {} gain table(s)", path.display(), file.len());
            Some(Arc::new(file))
        }
        Err(error) => {
            log::warn!("{error:#}; the gain tables are computed instead");
            None
        }
    });
    control.set_table_file(file);
}

/// Seed a running control's live params and backend param store from a render
/// config — the config→control half of [`build_spatial_renderer`], shared with
/// the live profile switch (docs/config-profiles.md) so a profile activated at
/// boot and the same one activated live cannot drift. Returns whether the
/// seeded changes require a topology rebuild; the caller owns the rebuild.
pub fn seed_control_from_render_config(
    control: &RendererControl,
    render_cfg: Option<&RenderConfig>,
) -> bool {
    // `requires_rebuild`: evaluation-only changes (mode, size intervals) that a
    // rebuild can serve by re-wrapping the current gain models. `model_changed`:
    // the backend, its params or its metrics changed, so the models themselves
    // must be rebuilt.
    let mut requires_rebuild = false;
    let mut model_changed = false;
    {
        // The hybrid curve, a point list kept out of the registry (the legs,
        // smoothing and metric are registry rows, seeded below). A curve of
        // fewer than two points falls back to the default.
        let hybrid_curve = render_cfg.map(|cfg| {
            cfg.hybrid_curve
                .clone()
                .filter(|points| points.len() >= 2)
                .unwrap_or_else(|| renderer::live_params::HybridLiveParams::default().curve)
        });
        // Replay persisted generic plugin param values, and migrate the legacy
        // dedicated keys (barycenter_localize / experimental_distance_*) into the
        // same bag so old configs keep working. All are read at the rebuild below
        // via each backend's schema.
        if let Some(cfg) = render_cfg {
            use renderer::backend_params::ParamValue;
            if !cfg.backend_params.is_empty() {
                model_changed = true;
            }
            // Every plugin kind's values (the generators' and the phantom
            // stage's legacy keys migrated), in one store.
            control.seed_plugin_params(renderer::plugin::PluginParams::from_config(cfg));
            let mut migrate = |backend_id: &str, key: &str, value: Option<ParamValue>| {
                if let Some(value) = value {
                    control.set_backend_param(backend_id, key, value);
                    model_changed = true;
                }
            };
            migrate(
                "barycenter",
                "localize",
                cfg.barycenter_localize.map(ParamValue::Float),
            );
            migrate(
                "experimental_distance",
                "distance_floor",
                cfg.experimental_distance_distance_floor
                    .map(ParamValue::Float),
            );
            migrate(
                "experimental_distance",
                "min_active_speakers",
                cfg.experimental_distance_min_active_speakers
                    .map(|v| ParamValue::Int(v as i64)),
            );
            migrate(
                "experimental_distance",
                "max_active_speakers",
                cfg.experimental_distance_max_active_speakers
                    .map(|v| ParamValue::Int(v as i64)),
            );
            migrate(
                "experimental_distance",
                "position_error_floor",
                cfg.experimental_distance_position_error_floor
                    .map(ParamValue::Float),
            );
            migrate(
                "experimental_distance",
                "position_error_nearest_scale",
                cfg.experimental_distance_position_error_nearest_scale
                    .map(ParamValue::Float),
            );
            migrate(
                "experimental_distance",
                "position_error_span_scale",
                cfg.experimental_distance_position_error_span_scale
                    .map(ParamValue::Float),
            );
            // VBAP spread tuning moved from dedicated config keys / LiveParams
            // into the same bag; migrate legacy keys so old configs keep working.
            migrate(
                "vbap",
                "spread_min",
                renderer::config_fields::vbap_spread_min::get(cfg).map(ParamValue::Float),
            );
            migrate(
                "vbap",
                "spread_max",
                renderer::config_fields::vbap_spread_max::get(cfg).map(ParamValue::Float),
            );
            migrate(
                "vbap",
                "spread_from_distance",
                renderer::config_fields::spread_from_distance::get(cfg).map(ParamValue::Bool),
            );
            migrate(
                "vbap",
                "spread_distance_range",
                renderer::config_fields::spread_distance_range::get(cfg).map(ParamValue::Float),
            );
            migrate(
                "vbap",
                "spread_distance_curve",
                renderer::config_fields::spread_distance_curve::get(cfg).map(ParamValue::Float),
            );
            migrate(
                "vbap",
                "size_to_spread_mode",
                cfg.size_to_spread_mode
                    .map(|mode| ParamValue::Text(mode.as_str().to_string())),
            );
        }
        {
            let mut live = control.live.write();
            if let Some(curve) = hybrid_curve {
                if live.hybrid.curve != curve {
                    live.hybrid.curve = curve;
                    model_changed = true;
                }
            }
            // Declared options whose groups shape the topology or the
            // evaluation layer (room, distance, …): seeded here, before the
            // caller decides whether to rebuild, and folded into that decision.
            if let Some(render) = render_cfg {
                match renderer::options::seed_rebuilding_rows_from_config(
                    &mut live,
                    render,
                    &renderer::options::OptionEnv::of(control),
                ) {
                    renderer::options::Rebuild::Topology => model_changed = true,
                    renderer::options::Rebuild::Evaluation => requires_rebuild = true,
                    renderer::options::Rebuild::None => {}
                }
                renderer::options::warn_absent_backends(
                    &live,
                    render,
                    &renderer::options::OptionEnv::of(control),
                );
            }
            // Per-frame live params (no topology rebuild): seed from config so a
            // saved value is honoured at startup, not only after an OSC tweak.
            if let Some(mode) = render_cfg.and_then(|cfg| cfg.size_to_spread_mode) {
                live.size_to_spread_mode = mode;
            }
            // Binaural: the options are registry rows (seeded with the others
            // by `seed_live_from_config`). Seeded here: the ear mutes, and the
            // persisted recenter reference and axis calibration, so the
            // centering survives an engine rebuild (mpv track change) and a
            // restart. `head_pose` / `last_raw` stay at their defaults: the
            // first incoming OSC packet re-derives the centered pose.
            if let Some(bin) = render_cfg.and_then(|cfg| cfg.binaural.as_ref()) {
                if let Some(mutes) = bin.ear_mutes {
                    for (ear, muted) in live.binaural.ears.iter_mut().zip(mutes) {
                        ear.muted = muted;
                    }
                }
                if let Some(ht) = bin.head_tracking.as_ref() {
                    if let Some(q) = ht.reference_quat {
                        live.binaural.tracking.reference =
                            renderer::binaural::HeadPose::from_quat_array(q);
                    }
                    if let Some(q) = ht.axes_quat {
                        live.binaural.tracking.axes =
                            renderer::binaural::HeadPose::from_quat_array(q);
                    }
                }
            }
        }
    }
    if model_changed {
        // Same rule as an OSC change to the model (`osc::dispatch`): bump the
        // geometry generation so every rebuild after this seed, the crossover
        // band renderers' included, builds new gain models instead of
        // re-wrapping the ones built before the config was applied.
        control.bump_geometry_generation();
    }
    requires_rebuild || model_changed
}

/// Seed the host-runtime live state (monitoring cadences, ramp mode, declared
/// options, DRC selection) from a render config. Shared by the embedded engine
/// boot ([`crate::engine::Engine::from_paths`]) and the live profile switch;
/// the CLI seeds the same fields through its arg-aware bootstrap.
pub fn seed_runtime_state_from_render_config(
    control: &RendererControl,
    render_cfg: Option<&RenderConfig>,
) {
    // Fallback comes from the host (recorded on the control at boot), not from
    // a literal here: this same seed is replayed by the live profile switch,
    // which has no idea which host it is running in.
    control.seed_cadences_from_config(
        render_cfg.and_then(|c| c.meter_rate),
        render_cfg.and_then(|c| c.diag_rate),
    );

    // Object-transition ramp mode: honour `render.ramp_mode` (default "sample";
    // "frame" and "interp" evaluate the gains once per block and interpolate
    // them across it, the cheaper choices for constrained hardware). Both the
    // requested-mode mutex and the live snapshot field must be set — the
    // render loop reads the latter.
    let ramp_mode = render_cfg
        .and_then(|cfg| cfg.options.ramp_mode)
        .unwrap_or(renderer::options::defaults::ramp_mode);
    control.live.write().options.ramp_mode = ramp_mode;
    // Logged here, with the mode the run renders with: the constructor only
    // knows the declared default it starts from.
    log::info!("Ramp mode: {}", ramp_mode.as_str());

    // Declared live options (registry rows) plus their param bags and the
    // virtual bed: one shared registry seed, same call as the CLI bootstrap.
    if let Some(render) = render_cfg {
        renderer::options::seed_live_from_config(
            &mut control.live.write(),
            render,
            &renderer::options::OptionEnv::of(control),
        );
    }

    // DRC selection. The decode-side mode is pushed to the bridge lazily by
    // the host (see the engine's `sync_live_options`); the bridge's supported-mode
    // list is host knowledge and stays with the host.
    {
        let mut live = control.live.write();
        live.options.drc_mode = render_cfg
            .and_then(|c| c.options.drc_mode.clone())
            .unwrap_or_else(|| "Off".to_string());
    }
}

/// Record the bridges a host runs with as the live `render.bridge_path(s)` —
/// what Studio shows and edits, and what a save writes back. Every host
/// records the paths it was *asked* for: its own override (CLI flags, the C
/// config's `bridge_path` list) else the config's. Never auto-discovered
/// ones: a bridge found next to the host binary is that host's, and saving it
/// would write, say, the mpv bundle's bridge into the config every host
/// shares. A host override that differs from the config is unsaved state.
pub fn record_bridge_paths(
    control: &RendererControl,
    host_override: &[std::path::PathBuf],
    config_bridges: &[std::path::PathBuf],
) {
    let recorded = if host_override.is_empty() {
        config_bridges
    } else {
        host_override
    };
    if recorded != config_bridges {
        control.mark_dirty();
    }
    control.set_bridge_paths(recorded.to_vec());
}

/// Record the config's `render.input_pipe` as the live input path, so a save
/// writes it back. A host that reads a different input records that one after
/// this (the CLI records the path it actually opened). Without it, a host that
/// never sets an input path — the embedded engine, its no-bridge runtime —
/// saves an unset input path, which erases `render.input_pipe` from the
/// config every host shares.
pub fn record_input_path(control: &RendererControl, render_cfg: Option<&RenderConfig>) {
    control.set_input_path(
        render_cfg
            .and_then(|cfg| cfg.input_pipe.as_deref())
            .map(|path| path.display().to_string()),
    );
}

/// What a host records on a freshly built renderer's control besides the
/// renderer itself. See [`seed_host_state`].
pub struct HostStateSeed<'a> {
    /// The config file the host runs on: its path and load status (About),
    /// its profiles view, and where Save writes.
    pub config_path: Option<&'a std::path::Path>,
    /// The config the host runs: the file, or the live handoff it restored
    /// in its place, with the host's own overrides folded into its render
    /// section. The one source of the settings seeded, the profiles view and
    /// the load status, as for [`crate::engine::Engine::from_host`]. `None` is
    /// a host on the built-in defaults.
    pub config: Option<&'a renderer::config::Config>,
    /// `config` carries the unsaved state of a live handoff (a clean
    /// handoff, which only says which profile ran, does not): what runs is
    /// unsaved.
    pub live_restored: bool,
    /// The bridge paths the host itself was asked for (CLI flags, the C
    /// config's field); the config's own come from `config`.
    pub requested_bridge_paths: &'a [std::path::PathBuf],
    /// This host's monitoring cadence fallback, meter then diag, in Hz.
    pub cadence_defaults_hz: (f32, f32),
}

/// Record the host-side state every live-state bundle carries: the bridge paths
/// ([`record_bridge_paths`]), the config path, load status and profiles view,
/// the unsaved mark of a restored live handoff, the cadence fallback and the
/// runtime seed ([`seed_runtime_state_from_render_config`]).
///
/// The no-bridge runtime of both hosts ([`crate::degraded::NoBridgeRuntime`])
/// records it, so a renderer that came up without a decoder publishes — and
/// saves — the same state as one that did ([`crate::engine::Engine::from_host`]).
/// Like the engine, it takes the settings, the unsaved mark, the load status
/// and the profiles view from the one config the host loaded, never from a
/// second look at the path: the handoff cached for a path can change between
/// a host's load and this call (another start in the process consuming a
/// newer one, a Save clearing it), and a host that read the file before an
/// instance handed its state over must not run one and publish the other.
pub fn seed_host_state(control: &RendererControl, seed: &HostStateSeed<'_>) {
    let render_cfg = seed.config.and_then(|config| config.render.as_ref());
    record_bridge_paths(
        control,
        seed.requested_bridge_paths,
        &render_cfg.map(RenderConfig::bridges).unwrap_or_default(),
    );
    record_input_path(control, render_cfg);
    // State restored from a live-handoff sidecar is by definition unsaved.
    if seed.live_restored {
        control.mark_dirty();
    }
    if let Some(path) = seed.config_path {
        control.set_config_path(path.to_path_buf());
        // Whether the config actually loaded, so Studio's About can compare
        // hosts; the config can't tell, `load_or_default` collapses a
        // missing or broken file into defaults. A restored handoff that was
        // the previous instance's fallback keeps parse_error.
        let status = match seed.config {
            Some(config) => renderer::config::live_load_status(path, config, seed.live_restored),
            None => renderer::config::Config::load_status(path),
        };
        control.set_config_status(Some(status.as_str().to_string()));
        // Client-visible profiles view (active name + list); see
        // docs/config-profiles.md. The config's, as the engine publishes it
        // (a restored handoff is built over the file, with the handed-over
        // profile active); a host without one runs the built-in defaults.
        control.set_profiles_info(
            seed.config
                .map(renderer::config::Config::profiles_info)
                .unwrap_or_else(|| renderer::config::Config::default().profiles_info()),
        );
    }
    // Declared before the seed, which falls back to it; a later profile
    // switch, which replays the same seed, falls back to it too.
    let (meter_hz, diag_hz) = seed.cadence_defaults_hz;
    control.set_cadence_defaults_hz(meter_hz, diag_hz);
    seed_runtime_state_from_render_config(control, render_cfg);
}

/// The checks a render section has to pass before a renderer is built on it
/// ([`build_spatial_renderer`]) or it replaces a running engine's
/// ([`apply_render_config_live`]): a room or a distance model that is no
/// room and no model has no reading to fall back on, and fails it. A number
/// out of its range does not: the registry's rows bring it within, at a start
/// as in a switch. A switch, a resume and a reload run the checks before they
/// change anything, so a section that would fail is refused whole rather than
/// half-applied under its name, or committed as the profile the next start
/// fails on.
pub fn check_render_config(render_cfg: &RenderConfig) -> Result<()> {
    renderer::config_fields::room::resolve(render_cfg).map_err(|e| anyhow!(e))?;
    if let Some(model) = render_cfg.vbap_distance_model.as_deref() {
        DistanceModel::from_str(model).map_err(|e| anyhow!("Invalid distance model: {}", e))?;
    }
    Ok(())
}

/// Re-apply a render config to a RUNNING engine — the live profile switch
/// (docs/config-profiles.md). Covers the construction-path seeding minus what
/// needs a new renderer instance (input plumbing, output device, bridge):
/// those land in the saved config and take effect at the next start. The
/// caller stages the new layout and triggers the topology rebuild — a switch
/// always rebuilds, so the `requires_rebuild` result is not surfaced here. It
/// has also read the section's gain table file ([`seed_table_file`]), before it
/// staged anything.
pub fn apply_render_config_live(
    control: &RendererControl,
    render_cfg: &RenderConfig,
) -> Result<()> {
    check_render_config(render_cfg)?;
    {
        let mut live = control.live.write();
        // Absent-means-default first: the shared seeds below only assign the
        // fields the config pins. That is correct at construction, where the
        // live params start at their defaults — but on a running control an
        // absent key would silently keep the OUTGOING profile's value (the
        // persist layer deliberately stores defaults as absence), and the
        // next profile op would then commit that leak into the incoming
        // profile. First the profile-covered state that is no registry row,
        // then every registry row (`reset_live_to_defaults`, last: the
        // binaural rows' defaults land on the fresh binaural state).
        //
        // The hybrid backend's curve (a point list, seeded below): back to
        // the default first, so the seed finds the model changed only when
        // the incoming profile's curve differs from it.
        live.hybrid.curve = renderer::live_params::HybridLiveParams::default().curve;
        // Seeded below only when the config pins it.
        live.size_to_spread_mode = Default::default();
        // The binaural stage's state beside its registry rows (the ear mutes,
        // the head-tracking reference and axes), seeded below from the
        // config when it holds them.
        live.binaural = renderer::live_params::BinauralLiveParams::default();
        let env = renderer::options::OptionEnv::of(control);
        renderer::options::reset_live_to_defaults(&mut live, &env);
        // The two rows the render thread reads every frame to scale its
        // output, seeded under the same lock as the reset, so that no frame
        // rendered during the switch sees them at their defaults instead of
        // the incoming profile's (the full seed below seeds them again).
        for key in ["auto_gain", "use_loudness"] {
            let spec = renderer::options::find(key).expect("a registry row");
            (spec.config_seed)(&mut live, render_cfg, &env);
        }
        // The spread fallbacks (used when the vbap param bag has no entry),
        // as construction seeds them.
        renderer::options::seed_spread_fallbacks(&mut live, render_cfg);
    }
    // The replay in `seed_control_from_render_config` only inserts; without
    // the clear, the outgoing profile's plugin params would survive the
    // switch (and be committed into the incoming profile on the next save).
    control.clear_plugin_params();
    seed_control_from_render_config(control, Some(render_cfg));
    seed_runtime_state_from_render_config(control, Some(render_cfg));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hint most tests build against.
    const HINT: RVbapCartesianDefaults = RVbapCartesianDefaults {
        x_size: 9,
        y_size: 9,
        z_size: 5,
        z_neg_size: 0,
        allow_negative_z: true,
    };

    /// The renderer of `cfg` on 7.1.4 before its control is seeded.
    fn constructed(
        cfg: Option<&RenderConfig>,
        hint: RVbapCartesianDefaults,
        preferred: RVbapTableMode,
    ) -> Result<SpatialRenderer> {
        construct(
            &HostBuildOptions::default(),
            SpeakerLayout::preset("7.1.4").expect("preset layout"),
            48_000,
            EvaluationGrid::from_hint(hint, preferred),
            preferred,
            cfg,
        )
    }

    /// A Cartesian size of no cell is one cell, as the registry reads it: a
    /// section a switch accepts is one a start builds
    /// (mgth/Omniphony#1083, review round 8), and both end on the same grid.
    #[test]
    fn a_grid_size_of_zero_is_one_cell_at_a_start_and_in_a_switch() {
        for mode in ["precomputed_cartesian", "realtime", "auto"] {
            for (x, y, z) in [(0, 7, 4), (7, 0, 4), (7, 7, 0)] {
                let section = RenderConfig {
                    render_evaluation_mode: Some(mode.into()),
                    evaluation_cartesian_x_size: Some(x),
                    evaluation_cartesian_y_size: Some(y),
                    evaluation_cartesian_z_size: Some(z),
                    ..RenderConfig::default()
                };
                let sizes = |renderer: &SpatialRenderer| {
                    let control = renderer.renderer_control();
                    let grid = control.live.read().evaluation.cartesian;
                    (grid.x_size, grid.y_size, grid.z_size)
                };
                let started =
                    constructed(Some(&section), HINT, RVbapTableMode::Cartesian).expect("a start");
                let expected = (x.max(1), y.max(1), z.max(1));
                assert_eq!(sizes(&started), expected, "{mode} {x} {y} {z}");
                let built = started.renderer_control().active_topology().grid;
                assert_eq!(
                    built.map(|grid| grid.cartesian),
                    Some(started.renderer_control().live.read().evaluation.cartesian),
                );

                let switched = test_renderer();
                apply_render_config_live(&switched.renderer_control(), &section).expect("a switch");
                assert_eq!(sizes(&switched), expected, "{mode} {x} {y} {z}");
            }
        }
    }

    /// A gain table file that cannot be read does not stop a start.
    #[test]
    fn a_start_reads_the_gain_table_file() {
        let dir = renderer::test_support::TempDir::new("start-table-file");
        let path = dir.join("room.vbap");
        let naming = |path: std::path::PathBuf| RenderConfig {
            render_evaluation_mode: Some("precomputed_cartesian".into()),
            vbap_table: Some(path),
            ..RenderConfig::default()
        };
        let section = naming(path.clone());
        let tables = crate::table_file::sample_tables(
            section.clone(),
            None,
            Ok((HINT, RVbapTableMode::Cartesian)),
        )
        .expect("tables, though the file is not there");
        std::fs::write(&path, tables.to_bytes().expect("a file")).expect("written");

        let start = |section: &RenderConfig| {
            build_spatial_renderer(
                &HostBuildOptions::default(),
                SpeakerLayout::preset("7.1.4").expect("preset layout"),
                48_000,
                HINT,
                RVbapTableMode::Cartesian,
                Some(section),
            )
            .expect("a start")
            .renderer_control()
        };
        assert!(
            start(&naming(dir.join("missing.vbap")))
                .table_file()
                .is_none()
        );
        assert_eq!(start(&section).table_file().map(|file| file.len()), Some(1));
    }

    /// A room or a distance model that names none fails a start as it fails a
    /// switch, before anything is built or changed.
    #[test]
    fn a_malformed_room_or_distance_model_is_refused() {
        for (section, reason) in [
            (
                RenderConfig {
                    room_ratio: Some("wide".into()),
                    ..RenderConfig::default()
                },
                "room-ratio",
            ),
            (
                RenderConfig {
                    vbap_distance_model: Some("cubic".into()),
                    ..RenderConfig::default()
                },
                "distance model",
            ),
        ] {
            let started = constructed(Some(&section), HINT, RVbapTableMode::Cartesian);
            let error = started.err().expect("no start").to_string();
            assert!(error.contains(reason), "{error}");
            let switched = apply_render_config_live(&test_renderer().renderer_control(), &section);
            let error = switched.expect_err("no switch").to_string();
            assert!(error.contains(reason), "{error}");
        }
    }

    /// What a renderer is built on, before any seed of its control: the live
    /// state and the first topology.
    fn first_build(
        cfg: &RenderConfig,
        hint: RVbapCartesianDefaults,
    ) -> (
        renderer::live_params::LiveParams,
        std::sync::Arc<renderer::live_params::RenderTopology>,
        renderer::live_params::VbapModelRebuildParams,
    ) {
        let renderer = constructed(Some(cfg), hint, RVbapTableMode::Cartesian).expect("renderer");
        let control = renderer.renderer_control();
        let captured = control.backend_rebuild_params().and_then(|p| p.vbap);
        assert!(
            !seed_control_from_render_config(&control, Some(cfg)),
            "the seed that follows changes nothing"
        );
        (
            (*control.live.read()).clone(),
            control.active_topology(),
            captured.expect("a VBAP build"),
        )
    }

    /// `realtime` in a forced grid once read as no choice: the first topology
    /// was planned on the bridge's table, then replaced. `auto` there is the
    /// bridge's own table.
    #[test]
    fn the_first_topology_is_evaluated_as_the_config_says() {
        use renderer::live_params::LiveEvaluationMode;
        use renderer::render_backend::EffectiveEvaluationMode;
        for (stored, live_mode, effective) in [
            (
                "realtime",
                LiveEvaluationMode::Realtime,
                EffectiveEvaluationMode::Realtime,
            ),
            (
                "auto",
                LiveEvaluationMode::PrecomputedCartesian,
                EffectiveEvaluationMode::PrecomputedCartesian,
            ),
        ] {
            let cfg = RenderConfig {
                evaluation_grid: Some("custom".into()),
                render_evaluation_mode: Some(stored.into()),
                ..RenderConfig::default()
            };
            let (live, topology, _) = first_build(&cfg, HINT);
            assert_eq!(live.evaluation.mode, live_mode, "{stored}");
            assert_eq!(topology.backend.evaluation_mode(), effective, "{stored}");
            assert_eq!(topology.grid.expect("a grid").mode, live_mode, "{stored}");
        }
    }

    /// A `vbap_allow_negative_z` left over next to a grid that follows the
    /// bridge: the polar cells span the elevations rendered, not the key's.
    /// So a start whose host settled the grid (which drops the key), one
    /// whose host did not, and a profile switch (which never does) lay out
    /// the same cells, and the steps a rebuild falls back on are theirs.
    #[test]
    fn the_polar_cells_span_the_elevations_rendered() {
        for (hinted, values) in [(false, 90), (true, 180)] {
            let hint = RVbapCartesianDefaults {
                allow_negative_z: hinted,
                ..HINT
            };
            let stale = RenderConfig {
                evaluation_grid: Some("bridge".into()),
                vbap_allow_negative_z: Some(!hinted),
                ..RenderConfig::default()
            };
            let mut settled = stale.clone();
            renderer::evaluation_grid::settle_config(
                &mut settled,
                EvaluationGrid::from_hint(hint, RVbapTableMode::Cartesian),
            );
            assert_eq!(settled.vbap_allow_negative_z, None);
            for cfg in [&settled, &stale] {
                let (live, topology, captured) = first_build(cfg, hint);
                assert_eq!(live.evaluation.allow_negative_z, hinted);
                assert_eq!(topology.grid.expect("a grid").allow_negative_z, hinted);
                assert_eq!(live.evaluation.polar.elevation_values, values, "a start");
                assert_eq!(captured.el_res_deg, 1);
            }

            let switched = constructed(None, hint, RVbapTableMode::Cartesian).expect("renderer");
            let control = switched.renderer_control();
            apply_render_config_live(&control, &stale).expect("a switch");
            let live = control.live.read();
            assert_eq!(live.evaluation.allow_negative_z, hinted);
            assert_eq!(live.evaluation.polar.elevation_values, values, "a switch");
        }
    }

    /// A room given in metres only, in a section that never went through a
    /// load (which derives the ratios), was built on the default room.
    #[test]
    fn a_room_in_metres_alone_is_the_room_built_in() {
        let cfg = RenderConfig {
            room_width_m: Some(4.0),
            room_front_m: Some(3.0),
            room_height_m: Some(2.4),
            ..RenderConfig::default()
        };
        let (live, topology, _) = first_build(&cfg, HINT);
        assert_eq!(topology.room.ratio, [1.0, 1.5, 1.2]);
        assert_eq!(live.room_ratio, topology.room.ratio);
    }

    /// Numbers out of their range are within it from the first topology on.
    #[test]
    fn the_first_topology_is_built_within_the_options_ranges() {
        let built = |cfg: RenderConfig| first_build(&cfg, HINT);
        let greatest = match renderer::options::find("master_gain").expect("a row").kind {
            renderer::options::OptionKind::Float { max, .. } => max,
            other => panic!("{other:?}"),
        };
        for (saved, expected) in [(200.0, greatest), (f32::INFINITY, 1.0), (f32::NAN, 1.0)] {
            let (live, ..) = built(RenderConfig {
                master_gain: Some(saved),
                ..RenderConfig::default()
            });
            assert_eq!(live.master_gain, expected, "{saved} dB");
        }
        for (saved, threshold, curve) in [(1e12, 100.0, 100.0), (f32::NAN, 1.0, 1.0)] {
            let (_, topology, _) = built(RenderConfig {
                distance_diffuse: Some(true),
                distance_diffuse_threshold: Some(saved),
                distance_diffuse_curve: Some(saved),
                ..RenderConfig::default()
            });
            assert!(topology.distance.diffuse);
            assert_eq!(topology.distance.diffuse_threshold, threshold, "{saved}");
            assert_eq!(topology.distance.diffuse_curve, curve, "{saved}");
        }
        for (saved, range) in [(1e12, 1000.0), (f32::INFINITY, 2.0), (-3.0, 0.01)] {
            let (live, _, captured) = built(RenderConfig {
                vbap_distance_max: Some(saved),
                ..RenderConfig::default()
            });
            assert_eq!(live.evaluation.polar.distance_max, range, "{saved}");
            assert_eq!(captured.distance_max, range, "{saved}");
            assert!(captured.spread_resolution > 0.0, "{saved}");
        }
    }

    fn test_renderer() -> SpatialRenderer {
        constructed(None, HINT, RVbapTableMode::Cartesian).expect("renderer")
    }

    /// The build constructs the renderer from the section it is given, not
    /// only seeds it: the panner's grid is the section's, and the seed that
    /// follows construction finds the model already built as configured
    /// (no geometry change, so no second model build).
    #[test]
    fn the_build_constructs_from_the_section() {
        let cfg = RenderConfig {
            vbap_azimuth_resolution: Some(24),
            vbap_distance_model: Some("linear".to_string()),
            room_ratio: Some("1.0,1.5,0.8".to_string()),
            ..Default::default()
        };
        let build = |cfg: Option<&RenderConfig>| {
            build_spatial_renderer(
                &HostBuildOptions::default(),
                SpeakerLayout::preset("7.1.4").expect("preset layout"),
                48_000,
                bridge_api::RVbapCartesianDefaults::BALANCED,
                bridge_api::RVbapTableMode::Cartesian,
                cfg,
            )
            .expect("renderer")
        };
        let configured = build(Some(&cfg));
        let unconfigured = build(None);
        let az_res = |renderer: &renderer::spatial_renderer::SpatialRenderer| {
            renderer
                .renderer_control()
                .backend_rebuild_params()
                .and_then(|params| params.vbap)
                .expect("a VBAP build")
                .az_res_deg
        };
        assert_eq!(az_res(&configured), 15, "360 / 24 cells");
        assert_ne!(az_res(&unconfigured), 15);
        assert_eq!(
            configured.renderer_control().geometry_generation(),
            unconfigured.renderer_control().geometry_generation(),
            "the seed found the configured model already built"
        );
    }

    /// A live profile switch leaves nothing of the outgoing profile in the
    /// profile-covered state that is no registry row: the spread fallbacks
    /// take the incoming section's legacy keys or their defaults, and the
    /// hybrid curve and the size-to-spread mode go back to their defaults
    /// unless it pins them. The registry rows it also resets (`auto_gain`,
    /// the auto-gain ceiling) read the incoming section as well.
    #[test]
    fn a_profile_switch_keeps_nothing_of_the_outgoing_profile() {
        use renderer::render_backend::SizeToSpreadMode;
        let renderer = test_renderer();
        let control = renderer.renderer_control();
        let outgoing = |control: &RendererControl| {
            let mut live = control.live.write();
            live.spread_min = 0.3;
            live.spread_max = 0.4;
            live.spread_from_distance = true;
            live.spread_distance_range = 7.0;
            live.spread_distance_curve = 3.0;
            live.hybrid.curve = vec![[0.0, 0.5], [1.0, 0.5]];
            live.size_to_spread_mode = SizeToSpreadMode::Mean;
            live.options.auto_gain = true;
            live.options.use_loudness = false;
            live.options.auto_gain_ceiling_db = -6.0;
        };
        use renderer::config_fields::{
            spread_distance_curve, spread_distance_range, spread_from_distance, vbap_spread_max,
            vbap_spread_min,
        };

        // An incoming section that pins none of them: every default, and the
        // gain models kept (the curve is back at the default before its seed
        // compares, so it is no model change).
        outgoing(&control);
        let generation = control.geometry_generation();
        apply_render_config_live(&control, &RenderConfig::default()).expect("switch");
        assert_eq!(control.geometry_generation(), generation, "models kept");
        {
            let live = control.live.read();
            assert_eq!(live.spread_min, vbap_spread_min::DEFAULT);
            assert_eq!(live.spread_max, vbap_spread_max::DEFAULT);
            assert_eq!(live.spread_from_distance, spread_from_distance::DEFAULT);
            assert_eq!(live.spread_distance_range, spread_distance_range::DEFAULT);
            assert_eq!(live.spread_distance_curve, spread_distance_curve::DEFAULT);
            assert_eq!(
                live.hybrid.curve,
                renderer::live_params::HybridLiveParams::default().curve
            );
            assert_eq!(live.size_to_spread_mode, SizeToSpreadMode::default());
            assert_eq!(
                live.options.auto_gain,
                renderer::options::defaults::auto_gain
            );
            assert_eq!(
                live.options.use_loudness,
                renderer::options::defaults::use_loudness
            );
            assert_eq!(
                live.options.auto_gain_ceiling_db,
                renderer::options::defaults::auto_gain_ceiling_db
            );
        }

        // An incoming section that pins them: its values.
        outgoing(&control);
        let mut section = RenderConfig {
            hybrid_curve: Some(vec![[0.0, 1.0], [2.0, 0.0]]),
            size_to_spread_mode: Some(SizeToSpreadMode::Mean),
            ..RenderConfig::default()
        };
        section.vbap_spread_min = Some(0.1);
        section.vbap_spread_max = Some(0.9);
        section.spread_from_distance = Some(true);
        section.spread_distance_range = Some(4.0);
        section.spread_distance_curve = Some(2.0);
        section.options.auto_gain = Some(true);
        section.options.use_loudness = Some(true);
        section.options.auto_gain_ceiling_db = Some(-3.0);
        apply_render_config_live(&control, &section).expect("switch");
        let live = control.live.read();
        assert_eq!(
            (
                live.spread_min,
                live.spread_max,
                live.spread_from_distance,
                live.spread_distance_range,
                live.spread_distance_curve,
            ),
            (0.1, 0.9, true, 4.0, 2.0)
        );
        assert_eq!(live.hybrid.curve, vec![[0.0, 1.0], [2.0, 0.0]]);
        assert_eq!(live.size_to_spread_mode, SizeToSpreadMode::Mean);
        assert!(live.options.auto_gain);
        assert!(live.options.use_loudness);
        assert_eq!(live.options.auto_gain_ceiling_db, -3.0);
    }

    /// The boot path a host takes, end to end: a float option written into
    /// config.yaml as NaN, an infinity or 1e30, or a count past what its table
    /// or its type holds, never reaches the live state outside its bounds —
    /// not through the values the renderer is built with, not through the
    /// copies the boot makes before and after the registry seed, not through
    /// a profile switch to the same section. A file that is refused, or a
    /// renderer that refuses to build, is an answer too.
    #[test]
    fn a_hostile_float_in_the_file_never_reaches_the_live_state() {
        use renderer::options::{LIVE_OPTIONS, OptionKind};
        use std::sync::Mutex;

        /// Where the file holds an option: the section under `render`
        /// (dotted), and its key there. The headphone options sit in
        /// `binaural`, under shorter names.
        fn place(key: &'static str) -> (&'static str, &'static str) {
            const SECTIONS: [(&str, &str); 3] = [
                ("reverb_", "binaural.reverb"),
                ("reflections_", "binaural.reflections"),
                ("head_tracking_", "binaural.head_tracking"),
            ];
            for (prefix, section) in SECTIONS {
                if let Some(field) = key.strip_prefix(prefix) {
                    return (section, field);
                }
            }
            match key {
                "binaural_lfe_gain_db" => ("", key),
                "binaural_ear_gains" => ("binaural", "ear_gains"),
                "binaural_unit_scale_m" => ("binaural", "unit_scale_m"),
                "binaural_head_radius_m" => ("binaural", "head_radius_m"),
                _ if key.starts_with("brir_") => ("binaural", key),
                _ => ("", key),
            }
        }

        /// The file whose `key` is `value`, over a small grid.
        fn file(key: &'static str, value: &str) -> String {
            let mut yaml = "render:\n".to_owned();
            for (axis, cells) in [
                ("evaluation_cartesian_x_size", 5),
                ("evaluation_cartesian_y_size", 5),
                ("evaluation_cartesian_z_size", 3),
            ] {
                if axis != key {
                    yaml.push_str(&format!("  {axis}: {cells}\n"));
                }
            }
            let (section, field) = place(key);
            let mut indent = "  ".to_owned();
            for name in section.split('.').filter(|name| !name.is_empty()) {
                yaml.push_str(&format!("{indent}{name}:\n"));
                indent.push_str("  ");
            }
            yaml.push_str(&format!("{indent}{field}: {value}\n"));
            yaml
        }

        /// Whether the section holds a key nothing reads: the option was
        /// written in the wrong place, and its boot checks nothing.
        fn unread(render: &RenderConfig) -> bool {
            let binaural = render.binaural.as_ref();
            let sections = [
                Some(&render.extra),
                binaural.map(|b| &b.extra),
                binaural.and_then(|b| b.reverb.as_ref()).map(|r| &r.extra),
                binaural
                    .and_then(|b| b.reflections.as_ref())
                    .map(|r| &r.extra),
                binaural
                    .and_then(|b| b.head_tracking.as_ref())
                    .map(|h| &h.extra),
            ];
            sections
                .into_iter()
                .flatten()
                .any(|extra| !extra.is_empty())
        }

        /// Boot from `yaml` as a host does, then switch to it from an empty
        /// section; the options outside their kind after either, or `None` when
        /// the file is refused or the renderer does not build.
        fn boot(yaml: &str) -> Option<Vec<String>> {
            let config = serde_yaml_ng::from_str::<renderer::config::Config>(yaml).ok()?;
            let render = config.render.unwrap_or_default();
            assert!(!unread(&render), "an option in the wrong place:\n{yaml}");
            let renderer = build_spatial_renderer(
                &HostBuildOptions::default(),
                SpeakerLayout::preset("7.1.4").expect("preset layout"),
                48_000,
                bridge_api::RVbapCartesianDefaults::BALANCED,
                bridge_api::RVbapTableMode::Cartesian,
                Some(&render),
            )
            .ok()?;
            let control = renderer.renderer_control();
            seed_runtime_state_from_render_config(&control, Some(&render));
            let outside = |when: &str| {
                let live = control.live.read();
                LIVE_OPTIONS
                    .iter()
                    .filter(|spec| !spec.kind.admits(&(spec.get_json)(&live)))
                    .map(|spec| format!("{} = {} {when}", spec.key, (spec.get_json)(&live)))
                    .collect::<Vec<_>>()
            };
            let mut bad = outside("after a boot");
            apply_render_config_live(&control, &RenderConfig::default()).expect("a switch");
            apply_render_config_live(&control, &render).expect("a switch");
            bad.extend(outside("after a switch"));
            Some(bad)
        }

        let violations = Mutex::new(Vec::new());
        let booted = Mutex::new(0usize);
        // One thread per option: each boot builds a renderer.
        std::thread::scope(|scope| {
            for spec in LIVE_OPTIONS {
                let values: &[&str] = match spec.kind {
                    OptionKind::Float { .. } => &[".nan", ".inf", "-.inf", "1e30", "-1e30"],
                    // A room is a text in the file, the ears a list.
                    OptionKind::FloatArray { .. } => &[
                        "[.nan, .nan]",
                        "[.inf, -.inf]",
                        "[1e30, -1e30]",
                        "nan,nan,nan",
                        "inf,1,1",
                        "1e30,-1e30,1e30",
                    ],
                    // Past an `i32`, an `i64` and a `u64`.
                    OptionKind::Int { .. } => &[
                        "-1",
                        "0",
                        "2147483647",
                        "2147483648",
                        "9223372036854775808",
                        "18446744073709551615",
                        "18446744073709551616",
                    ],
                    _ => continue,
                };
                let (violations, booted) = (&violations, &booted);
                scope.spawn(move || {
                    let mut seeded = 0;
                    for value in values {
                        let yaml = file(spec.key, value);
                        let Some(bad) = boot(&yaml) else { continue };
                        *booted.lock().unwrap() += 1;
                        seeded += 1;
                        violations.lock().unwrap().extend(
                            bad.into_iter()
                                .map(|b| format!("{}: {value} left {b}", spec.key)),
                        );
                    }
                    assert!(seeded > 0, "{}: no file booted", spec.key);
                });
            }
        });
        let violations = violations.into_inner().unwrap();
        assert!(
            violations.is_empty(),
            "the boot path let a hostile config value through:\n{}",
            violations.join("\n")
        );
        let booted = booted.into_inner().unwrap();
        assert!(booted > 150, "too few boots to mean anything: {booted}");
    }

    /// A renderer is constructed on the evaluation table mode the config sets,
    /// so the seed that follows finds nothing left to change. It used to start at `Auto` in the embedded host (unlike the
    /// CLI), and every engine creation — every track a player opens — with
    /// such a config then built the VBAP topology a second time.
    #[test]
    fn a_configured_table_mode_needs_no_second_topology_build() {
        let cfg = RenderConfig {
            render_evaluation_mode: Some("precomputed_cartesian".to_string()),
            ..Default::default()
        };
        // The bridge prefers the other table: the config must win.
        let renderer = constructed(Some(&cfg), HINT, RVbapTableMode::Polar).expect("renderer");
        let control = renderer.renderer_control();
        assert_eq!(
            control.live.read().evaluation.mode,
            renderer::live_params::LiveEvaluationMode::PrecomputedCartesian
        );
        assert!(!seed_control_from_render_config(&control, Some(&cfg)));
    }

    /// A host that never sets an input path of its own (the embedded engine,
    /// the no-bridge runtimes) must save the config's `render.input_pipe`
    /// back as it was, not erase it.
    #[test]
    fn a_save_keeps_the_configured_input_pipe() {
        let renderer = test_renderer();
        let control = renderer.renderer_control();
        let cfg = RenderConfig {
            input_pipe: Some(std::path::PathBuf::from("/tmp/orender.pipe")),
            ..Default::default()
        };
        let config = renderer::config::Config {
            render: Some(cfg),
            ..Default::default()
        };
        seed_host_state(
            &control,
            &HostStateSeed {
                config_path: None,
                config: Some(&config),
                live_restored: false,
                requested_bridge_paths: &[],
                cadence_defaults_hz: (10.0, 10.0),
            },
        );
        assert_eq!(control.input_path().as_deref(), Some("/tmp/orender.pipe"));

        let mut saved = renderer::config::Config::default();
        runtime_control::persist::store_live_into_config(&control, None, &mut saved);
        assert_eq!(
            saved.render.and_then(|r| r.input_pipe),
            Some(std::path::PathBuf::from("/tmp/orender.pipe"))
        );
    }

    /// Configs that together set an option of every group a boot applies.
    fn option_configs() -> Vec<(&'static str, RenderConfig)> {
        vec![
            (
                "polar grid",
                RenderConfig {
                    render_evaluation_mode: Some("precomputed_polar".into()),
                    vbap_azimuth_resolution: Some(100),
                    vbap_elevation_resolution: Some(45),
                    vbap_distance_res: Some(5),
                    vbap_distance_max: Some(3.0),
                    ..Default::default()
                },
            ),
            (
                "polar grid, negative elevations",
                RenderConfig {
                    render_evaluation_mode: Some("precomputed_polar".into()),
                    vbap_allow_negative_z: Some(true),
                    vbap_elevation_resolution: Some(60),
                    ..Default::default()
                },
            ),
            (
                "cartesian grid",
                RenderConfig {
                    render_evaluation_mode: Some("precomputed_cartesian".into()),
                    evaluation_cartesian_x_size: Some(7),
                    evaluation_cartesian_y_size: Some(6),
                    evaluation_cartesian_z_size: Some(4),
                    evaluation_cartesian_z_neg_size: Some(2),
                    render_evaluation_position_interpolation: Some(false),
                    ..Default::default()
                },
            ),
            (
                "room and distance",
                RenderConfig {
                    room_ratio: Some("1.0,1.5,0.7".into()),
                    room_ratio_lower: Some(0.3),
                    room_ratio_center_blend: Some(0.2),
                    vbap_distance_model: Some("linear".into()),
                    distance_diffuse: Some(true),
                    distance_diffuse_threshold: Some(0.5),
                    distance_diffuse_curve: Some(2.0),
                    ..Default::default()
                },
            ),
            (
                "binaural and master gain",
                RenderConfig {
                    master_gain: Some(-6.0),
                    binaural: Some(renderer::config::BinauralConfig {
                        output_mode: Some("binaural".into()),
                        mode: Some("cascaded".into()),
                        ear_gains: Some([0.8, 1.2]),
                        ear_mutes: Some([false, true]),
                        unit_scale_m: Some(2.0),
                        head_radius_m: Some(0.2),
                        hrir_source: Some("sofa".into()),
                        hrtf_sofa_path: Some("/data/hrtf/test.sofa".into()),
                        brir_head_tracking: Some(false),
                        brir_max_length_s: Some(1.5),
                        brir_tail_floor_db: Some(200.0),
                        brir_room_level_db: Some(-9.0),
                        head_tracking: Some(renderer::config::HeadTrackingConfig {
                            osc_address: Some("/rotation".into()),
                            format: Some("euler".into()),
                            smoothing: Some(0.5),
                            invert: Some(true),
                            ..Default::default()
                        }),
                        reverb: Some(renderer::config::ReverbConfig {
                            enabled: Some(true),
                            rt60_s: Some(9.0),
                            predelay_ms: Some(10.0),
                            ..Default::default()
                        }),
                        reflections: Some(renderer::config::ReflectionsConfig {
                            enabled: Some(true),
                            room_width_m: Some(50.0),
                            wall_cutoff_hz: Some(8000.0),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            (
                "realtime and metrics",
                RenderConfig {
                    render_evaluation_mode: Some("realtime".into()),
                    evaluation_object_size_intervals: Some(2),
                    distance_model_metric: Some("chebyshev".into()),
                    distance_diffuse_metric: Some("chebyshev".into()),
                    distance_diffuse_mirror_axes: Some("z".into()),
                    ..Default::default()
                },
            ),
            (
                "backends",
                RenderConfig {
                    render_backend: Some("hybrid".into()),
                    hybrid_external_backend: Some("experimental_distance".into()),
                    hybrid_internal_backend: Some("vbap".into()),
                    hybrid_curve_smoothing: Some(0.5),
                    hybrid_metric: Some("spherical".into()),
                    ..Default::default()
                },
            ),
        ]
    }

    fn built_with(cfg: Option<&RenderConfig>) -> SpatialRenderer {
        build_spatial_renderer(
            &HostBuildOptions::default(),
            SpeakerLayout::preset("7.1.4").expect("preset layout"),
            48_000,
            RVbapCartesianDefaults {
                allow_negative_z: false,
                ..HINT
            },
            RVbapTableMode::Cartesian,
            cfg,
        )
        .expect("renderer")
    }

    /// The cells below the floor follow the bridge's hint when the config
    /// leaves them unset, and the config's value otherwise.
    #[test]
    fn the_cells_below_the_floor_follow_the_bridge_unless_configured() {
        let hint = RVbapCartesianDefaults {
            z_neg_size: 4,
            ..HINT
        };
        let z_neg = |cfg: Option<&RenderConfig>| {
            constructed(cfg, hint, RVbapTableMode::Cartesian)
                .expect("renderer")
                .renderer_control()
                .active_topology()
                .grid
                .expect("a grid")
                .cartesian
                .z_neg_size
        };
        assert_eq!(z_neg(None), 4);
        let forced = |z_neg_size| RenderConfig {
            render_evaluation_mode: Some("precomputed_cartesian".into()),
            evaluation_cartesian_z_neg_size: z_neg_size,
            ..RenderConfig::default()
        };
        assert_eq!(z_neg(Some(&forced(None))), 4);
        assert_eq!(z_neg(Some(&forced(Some(2)))), 2);
    }

    /// Of the registry's settings, the seed that follows the construction asks
    /// for a rebuild only for the backends, which need the host's: a renderer built from a config finds
    /// every other setting of the topology already in force (the realtime
    /// evaluation and the metrics included), and is not built a second time
    /// at every boot.
    #[test]
    fn the_seed_rebuilds_only_for_the_backends() {
        for (name, cfg) in option_configs() {
            let hint = RVbapCartesianDefaults {
                allow_negative_z: false,
                ..HINT
            };
            let renderer =
                constructed(Some(&cfg), hint, RVbapTableMode::Cartesian).expect("renderer");
            let control = renderer.renderer_control();
            let rebuild = seed_control_from_render_config(&control, Some(&cfg));
            assert_eq!(rebuild, name == "backends", "{name}");
        }
    }

    /// A live profile switch lands every declared option where a boot on the
    /// same config lands (docs/config-profiles.md).
    #[test]
    fn a_profile_switch_lands_where_a_boot_on_the_same_config_lands() {
        for (name, cfg) in option_configs() {
            let booted = built_with(Some(&cfg));
            let booted = booted.renderer_control();
            seed_runtime_state_from_render_config(&booted, Some(&cfg));

            let switched = built_with(None);
            let switched = switched.renderer_control();
            seed_runtime_state_from_render_config(&switched, None);
            apply_render_config_live(&switched, &cfg).expect("switch");

            let booted = renderer::options::options_json(&booted.live.read());
            let switched = renderer::options::options_json(&switched.live.read());
            assert_eq!(booted, switched, "{name}");
        }
    }

    /// The demonstration backend is for contributors: a release build (no
    /// `example-backend` feature) must not offer it.
    #[test]
    fn the_example_backend_is_registered_only_with_its_feature() {
        let renderer = test_renderer();
        assert_eq!(
            renderer.renderer_control().has_backend("example"),
            cfg!(feature = "example-backend")
        );
    }

    /// A configured backend is applied after construction, so it must reach
    /// every model built afterwards, the crossover band renderers' included:
    /// the seed bumps the geometry generation, which they compare before
    /// reusing a model. An evaluation-only change keeps the generation, so its
    /// rebuild can still re-wrap the models.
    #[test]
    fn a_configured_backend_invalidates_the_models_built_before_it() {
        let renderer = test_renderer();
        let control = renderer.renderer_control();

        let before = control.geometry_generation();
        let eval_only = RenderConfig {
            render_evaluation_mode: Some("realtime".to_string()),
            ..Default::default()
        };
        assert!(seed_control_from_render_config(&control, Some(&eval_only)));
        assert_eq!(control.geometry_generation(), before);

        let backend = RenderConfig {
            render_backend: Some("barycenter".to_string()),
            ..Default::default()
        };
        assert!(seed_control_from_render_config(&control, Some(&backend)));
        assert!(control.geometry_generation() > before);
        let plan = control.prepare_topology_rebuild().expect("rebuild plan");
        let rebuilt = plan
            .build_topology_reusing(Some(&control.active_topology()))
            .expect("rebuild");
        assert_eq!(rebuilt.model_backend_id, "barycenter");
    }

    /// A host boot builds the crossover band engines exactly once, with the
    /// configured backend and crossover engine. They used to be built at
    /// construction on the defaults (VBAP, LR4) and rebuilt by the first frame
    /// once the config seed had landed: every band gain table sampled twice
    /// per start-up. A later live change still rebuilds them.
    #[test]
    fn a_boot_builds_the_band_tables_once_with_the_configured_options() {
        use renderer::live_params::CrossoverType;
        let cfg = RenderConfig {
            render_backend: Some("hybrid".to_string()),
            options: renderer::options::DeclaredOptionsConfig {
                crossover_type: Some(CrossoverType::Fir),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut layout = SpeakerLayout::preset("7.1.4").expect("preset layout");
        for (speaker, cutoff) in layout.speakers.iter_mut().zip([80.0, 200.0, 500.0]) {
            speaker.freq_low = Some(cutoff);
        }
        let mut renderer = build_spatial_renderer(
            &HostBuildOptions::default(),
            layout,
            48_000,
            bridge_api::RVbapCartesianDefaults {
                x_size: 9,
                y_size: 9,
                z_size: 5,
                z_neg_size: 0,
                allow_negative_z: true,
            },
            bridge_api::RVbapTableMode::Cartesian,
            Some(&cfg),
        )
        .expect("renderer");
        let control = renderer.renderer_control();
        // The host's own seed (crossover engine among the declared options).
        seed_runtime_state_from_render_config(&control, Some(&cfg));
        assert_eq!(renderer.speaker_stage_builds(), 0, "nothing built yet");

        let silence = vec![0.0f32; 40 * 2];
        for _ in 0..3 {
            renderer
                .render_frame(&silence, 2, &[], Vec::new(), false)
                .expect("render");
        }
        assert_eq!(renderer.speaker_stage_builds(), 1, "built once");
        let info = control.crossover_info().expect("crossover info");
        assert_eq!(info.engine, CrossoverType::Fir);
        assert!(info.bands > 1, "the layout has crossover bands");
        assert_eq!(control.active_topology().model_backend_id, "hybrid");
        // The published topology names the backend and the mode; only the
        // bands sampled tables.
        let topology = control.active_topology();
        assert_eq!(topology.backend.backend_id(), "hybrid");
        assert_ne!(
            topology.backend.evaluation_mode(),
            renderer::render_backend::EffectiveEvaluationMode::Realtime
        );
        assert!(!topology.backend.has_sampled_table());

        // A live crossover flip (Studio) still rebuilds: the band worker
        // builds the new set while the old one renders on.
        control.live.write().options.crossover_type = CrossoverType::Lr4;
        renderer
            .render_frame(&silence, 2, &[], Vec::new(), false)
            .expect("render");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while renderer.speaker_stage_rebuild_pending() {
            assert!(
                std::time::Instant::now() < deadline,
                "the worker never delivered"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
            renderer
                .render_frame(&silence, 2, &[], Vec::new(), false)
                .expect("render");
        }
        assert_eq!(renderer.speaker_stage_builds(), 2);
        assert_eq!(
            control.crossover_info().expect("crossover info").engine,
            CrossoverType::Lr4
        );
        // `prepare_speaker_stage` on an up-to-date stage is a no-op.
        renderer.prepare_speaker_stage().expect("prepare");
        assert_eq!(renderer.speaker_stage_builds(), 2);
    }

    /// The recorded bridge path is the one asked for, and asking for another
    /// than the config's is unsaved state.
    #[test]
    fn the_recorded_bridge_paths_are_the_requested_ones() {
        use std::path::PathBuf;
        let renderer = test_renderer();
        let control = renderer.renderer_control();
        let dirty = || {
            control
                .config_dirty
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let config = vec![PathBuf::from("/cfg/libbridge.so")];

        record_bridge_paths(&control, &[], &config);
        assert_eq!(control.bridge_paths(), config);
        assert!(!dirty());

        record_bridge_paths(&control, &[], &[]);
        assert!(control.bridge_paths().is_empty());
        assert!(!dirty());

        let host = vec![
            PathBuf::from("/host/liba_bridge.so"),
            PathBuf::from("/host/libb_bridge.so"),
        ];
        record_bridge_paths(&control, &host, &config);
        assert_eq!(control.bridge_paths(), host);
        assert!(dirty());
    }
}
