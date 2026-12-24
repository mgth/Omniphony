//! The gain tables a config makes the engine sample, for a file
//! (`orender generate-vbap`; `docs/from-file-evaluator-architecture.md`).

use crate::bridge_loader::{BridgeRequest, LoadedBridge, load_bridges};
use crate::degraded::{NO_BRIDGE_PREFERRED_MODE, NO_BRIDGE_VBAP_DEFAULTS};
use crate::renderer_build::{
    HostBuildOptions, build_spatial_renderer, seed_runtime_state_from_render_config,
};
use anyhow::{Result, ensure};
use bridge_api::{RVbapCartesianDefaults, RVbapTableMode};
use renderer::config::RenderConfig;
use renderer::evaluation_grid::{EvaluationGrid, settle_config};
use renderer::gain_tables::{GainTables, TableRecorder};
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
    render_cfg.vbap_table = None;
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
    recorder.finish()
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
}
