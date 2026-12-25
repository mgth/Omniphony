//! The gain tables a config makes the engine sample, for a file
//! (`orender generate-vbap`; `docs/from-file-evaluator-architecture.md`).

use crate::bridge_loader::{BridgeRequest, LoadedBridge, load_bridges};
use crate::degraded::{NO_BRIDGE_PREFERRED_MODE, NO_BRIDGE_VBAP_DEFAULTS};
use crate::renderer_build::{
    HostBuildOptions, build_spatial_renderer, seed_runtime_state_from_render_config,
};
use anyhow::{Context, Result, ensure};
use bridge_api::{RVbapCartesianDefaults, RVbapTableMode};
use renderer::config::RenderConfig;
use renderer::evaluation_grid::{EvaluationGrid, EvaluationGridSource, settle_config};
use renderer::gain_tables::file_config::TableKeys;
use renderer::gain_tables::{GainTables, ReadAhead, TableFile, TableRecorder};
use renderer::live_params::LiveEvaluationMode;
use std::path::Path;
use std::sync::Arc;

/// No table depends on it: only what the renderer builds beside them does.
const SAMPLE_RATE: u32 = 48_000;

/// The grid a bridge asks for, as an engine start reads it.
pub type BridgeGridHint = (RVbapCartesianDefaults, RVbapTableMode);

/// The hint of the first of `bridges`, the one a start of the standalone
/// renderer reads.
pub fn bridge_grid_hint(bridges: Result<BridgeRequest>) -> Result<BridgeGridHint> {
    let bridge = LoadedBridge::open(load_bridges(&bridges?)?.libs)?;
    Ok((
        bridge.vbap_cartesian_defaults(),
        bridge.preferred_vbap_table_mode(),
    ))
}

/// Sample the tables an engine started on `render_cfg` would sample, with
/// `layout` in place of the section's when it is given, and return them.
///
/// The renderer is built and seeded as a start does it
/// ([`crate::engine::Engine::from_host`]) and the bands are built by the
/// speaker stage itself, so the tables are recorded under the settings that a
/// start asks them by. `hint` is what that start's bridge says of the grid;
/// without one the tables are on the grid of a start without a bridge.
pub fn sample_tables(
    mut render_cfg: RenderConfig,
    layout: Option<&Path>,
    hint: Result<BridgeGridHint>,
) -> Result<GainTables> {
    // Sampled here, whatever file the config starts from.
    // For the config given, too, not for one another file carries.
    render_cfg.vbap_table = None;
    render_cfg.vbap_table_config = None;
    render_cfg.vbap_table_config_changes = None;
    if layout.is_none()
        && render_cfg.current_layout.is_some()
        && let Some(link) = &render_cfg.speaker_layout
    {
        log::warn!(
            "the config holds a layout and also names '{}': the tables are for the one it holds, \
             which a player uses, while `orender render` plays the file; give the file with \
             --speaker-layout to make its tables",
            link.display()
        );
    }
    let (layout, substitute) = crate::start_layout::start_layout(layout, Some(&render_cfg))?;
    ensure!(
        substitute.is_none(),
        "the config's speaker layout cannot be loaded: give one with --speaker-layout"
    );
    let (hint, preferred) = hint.unwrap_or_else(|error| {
        if grid_needs_a_hint(&render_cfg) {
            log::warn!(
                "the config leaves some or all of the evaluation grid to the decoder bridge and \
                 none loads here, so the default is used for it; a bridge that asks for another \
                 grid will not use these tables ({error:#})"
            );
        }
        (NO_BRIDGE_VBAP_DEFAULTS, NO_BRIDGE_PREFERRED_MODE)
    });
    settle_config(&mut render_cfg, EvaluationGrid::from_hint(hint, preferred));
    let mut renderer = build_spatial_renderer(
        &HostBuildOptions::default(),
        layout,
        SAMPLE_RATE,
        hint,
        preferred,
        Some(&render_cfg),
    )?;
    let control = renderer.renderer_control();
    seed_runtime_state_from_render_config(&control, Some(&render_cfg));

    let recorder = Arc::new(TableRecorder::default());
    control.set_table_recorder(Some(Arc::clone(&recorder)));
    renderer.prepare_speaker_stage()?;
    // A measured headphone room is loaded by a worker after the start, and
    // its loudspeakers then take the layout's place: their tables as well.
    renderer.set_synchronous_stage_builds(true);
    renderer.prepare_speaker_stage()?;
    let mut tables = recorder.finish()?;

    // The config as a Save writes it, on the grid of these tables whichever
    // bridge a renderer that takes it has.
    control.live.write().evaluation.source = EvaluationGridSource::Custom;
    let config = runtime_control::persist::live_section(&control);
    say_what_is_left_out(&render_cfg, &config);
    if let Err(error) = tables.set_config(&config) {
        log::warn!(
            "the file has the tables alone, a renderer cannot take its config from it: {error:#}"
        );
    }
    Ok(tables)
}

/// Name the files the config uses that are not in the one being made.
fn say_what_is_left_out(render_cfg: &RenderConfig, config: &RenderConfig) {
    let layout = config.current_layout.iter();
    let filtered: Vec<&str> = layout
        .flat_map(|layout| &layout.speakers)
        .filter(|speaker| speaker.correction_filter.is_some())
        .map(|speaker| speaker.name.as_str())
        .collect();
    if !filtered.is_empty() {
        log::warn!(
            "not in the file: the correction filters of {}; a renderer that takes its config from \
             the file uses its own",
            filtered.join(", ")
        );
    }
    let binaural = render_cfg.binaural.as_ref();
    for (what, path) in [
        ("HRTF", binaural.and_then(|b| b.hrtf_sofa_path.as_ref())),
        ("BRIR", binaural.and_then(|b| b.brir_sofa_path.as_ref())),
    ] {
        if path.is_some() {
            log::warn!("not in the file: the {what} file the config uses for headphones");
        }
    }
}

/// Where the config asks for it (`vbap_table_config`), put the rendering
/// settings its gain table file carries in the place of its own
/// ([`renderer::gain_tables::file_config`]). Once: a section a host has already
/// done this to is left as it is, with the flags it folded in since.
///
/// `flags`: what the command line says over the two keys of the section. They
/// are put there in any case, and are not this device's to save.
pub fn take_file_config(render: &mut RenderConfig, flags: &TableKeys) -> Result<()> {
    if render.file_config.is_some() {
        return Ok(());
    }
    try_file_config(render, flags)?;
    if let Some(config) = &render.file_config {
        log::info!("{}: its config is used", config.path().display());
        for note in config.notes() {
            log::info!("  {note}");
        }
    }
    Ok(())
}

/// [`take_file_config`] for a check: nothing is logged.
pub fn try_file_config(render: &mut RenderConfig, flags: &TableKeys) -> Result<()> {
    if render.file_config.is_some() {
        return Ok(());
    }
    let mut taken = Box::new(render.clone());
    flags.put_over(render);
    if render.vbap_table_config != Some(true) {
        return Ok(());
    }
    let file = TableFile::of(render).context(
        "there is no gain table file to take the config from: name one with --vbap-table or \
         `render.vbap_table`",
    )??;
    let config = file.config_over(&mut taken, flags);
    // For the renderer built from this section, on either config.
    render.table_read_ahead = Some(ReadAhead::new(file));
    let config = config?;
    crate::renderer_build::check_render_config(&taken).with_context(|| {
        format!(
            "the config of gain table file '{}'",
            config.path().display()
        )
    })?;
    flags.put_over(&mut taken);
    taken.table_read_ahead = render.table_read_ahead.take();
    taken.file_config = Some(Arc::new(config));
    *render = *taken;
    Ok(())
}

/// [`take_file_config`] for a host that goes on without: a player, or a
/// renderer that is already running.
pub fn take_file_config_or_own(render: &mut RenderConfig, flags: &TableKeys) {
    if let Err(error) = take_file_config(render, flags) {
        log::warn!("{error:#}; the config of this device is used instead");
    }
}

/// Whether what a bridge asks for changes the grid `render_cfg` settles on: a
/// custom grid too takes from it what its keys leave out.
fn grid_needs_a_hint(render_cfg: &RenderConfig) -> bool {
    let settled = |hint| settle_config(&mut render_cfg.clone(), hint).grid;
    let [mut one, mut other] =
        [EvaluationGrid::from_hint(NO_BRIDGE_VBAP_DEFAULTS, NO_BRIDGE_PREFERRED_MODE); 2];
    one.mode = LiveEvaluationMode::PrecomputedCartesian;
    other.mode = LiveEvaluationMode::PrecomputedPolar;
    other.allow_negative_z = !one.allow_negative_z;
    other.cartesian.x_size += 1;
    other.cartesian.y_size += 1;
    other.cartesian.z_size += 1;
    other.cartesian.z_neg_size += 1;
    settled(one) != settled(other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grid_the_config_does_not_say_whole_needs_a_hint() {
        let needs = |yaml: &str| grid_needs_a_hint(&serde_yaml_ng::from_str(yaml).unwrap());
        let sizes = "evaluation_grid: custom\nevaluation_cartesian_x_size: 6\n\
                     evaluation_cartesian_y_size: 6\nevaluation_cartesian_z_size: 3\n\
                     evaluation_cartesian_z_neg_size: 1\n";
        let mode = "render_evaluation_mode: precomputed_cartesian\n";
        let floor = "vbap_allow_negative_z: true\n";
        assert!(needs("{}"));
        assert!(needs("evaluation_grid: bridge"));
        assert!(needs(&format!("{sizes}{mode}")));
        assert!(needs(&format!("{sizes}{floor}")));
        assert!(needs(&format!("evaluation_grid: custom\n{mode}{floor}")));
        assert!(!needs(&format!("{sizes}{mode}{floor}")));
    }

    /// On the grid of the tables, and with nothing of the machine: the paths
    /// are the ones the config has.
    #[test]
    fn the_file_has_the_settings_of_the_config() {
        let dir = renderer::test_support::TempDir::new("table-file-config");
        let config = format!(
            "render_backend: barycenter\ncurrent_layout:\n  speakers:\n\
             \x20   - {{ name: FL, azimuth: -30, elevation: 0, correction_filter: {0}/fl.wav }}\n\
             \x20   - {{ name: FR, azimuth: 30, elevation: 0 }}\n\
             \x20   - {{ name: BC, azimuth: 180, elevation: 0 }}\n\
             input_pipe: {0}/pipe\nbinaural: {{ hrtf_sofa_path: {0}/ears.sofa }}\n",
            dir.path().display()
        );
        let mut hint = NO_BRIDGE_VBAP_DEFAULTS;
        (hint.x_size, hint.y_size, hint.z_size) = (4, 5, 3);
        let config = serde_yaml_ng::from_str(&config).unwrap();
        let tables = sample_tables(config, None, Ok((hint, RVbapTableMode::Cartesian))).unwrap();
        let bytes = tables.to_bytes().unwrap();
        let text = String::from_utf8_lossy(&bytes);
        for said in [
            r#""evaluation_grid":"custom""#,
            r#""evaluation_cartesian_x_size":4"#,
            r#""render_backend":"barycenter""#,
        ] {
            assert!(text.contains(said), "{said}");
        }
        assert!(!text.contains("table-file-config"), "a path of the machine");
        // Read back as it was written.
        let again = GainTables::from_bytes(bytes.clone()).unwrap();
        assert!(again.to_bytes().unwrap() == bytes);
    }
}
