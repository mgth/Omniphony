//! Unit tests for the spatial render path, one file per theme. This root holds
//! what several of them share: the imports, the renderers they build and the
//! signals they feed. Child module of `spatial_renderer`, so `super` resolves
//! to the renderer module and its private items; a theme's `use super::*`
//! reaches both. A helper only one theme uses lives in that theme's file.

use super::*;
// Types the tests construct directly. Imported here (not relied upon via
// `super::*`) so the production `mod.rs` only imports what its own code uses.
use crate::live_params::{LiveEvaluationMode, PreferredEvaluationMode};
use crate::render_backend::EffectiveEvaluationMode;
use crate::spatial_vbap::VbapTableMode;
use crate::speaker_layout::SpeakerLayout;
use crate::test_support;

mod band_builds;
mod bass_management;
mod binaural_brir;
mod binaural_hrir;
mod binaural_lfe;
mod binaural_virtual_room;
mod channel_mutes;
mod distance;
mod evaluation_tables;
mod panning;
mod ramps;
mod render_contract;
mod speakers;
mod switches;

/// Blocks of 40 samples that reach past the latency of a headphone render
/// (193 samples at 48 kHz): what the first one carries is heard by then.
const PAST_HEADPHONE_LATENCY: usize = 8;

/// A gain model that counts its `compute_gains` calls (equal gains over its
/// speakers), so a test can tell a table build (one call per grid cell) from
/// the build's smoke test (one call per reference position).
struct CountingModel {
    speakers: usize,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl crate::render_backend::GainModel for CountingModel {
    fn backend_id(&self) -> &'static str {
        "counting"
    }
    fn backend_label(&self) -> &'static str {
        "counting"
    }
    fn capabilities(&self) -> crate::render_backend::BackendCapabilities {
        crate::render_backend::BackendCapabilities {
            supports_realtime: true,
            supports_precomputed_polar: true,
            supports_precomputed_cartesian: true,
            ..Default::default()
        }
    }
    fn speaker_count(&self) -> usize {
        self.speakers
    }
    fn compute_gains(
        &self,
        _req: &crate::render_backend::RenderRequest,
        _scratch: &mut crate::render_backend::GainScratch,
        gains: &mut [f32],
    ) {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        gains.fill(1.0 / (self.speakers as f32).sqrt());
    }
    fn save_to_file(&self, _path: &std::path::Path, _layout: &SpeakerLayout) -> Result<()> {
        Ok(())
    }
}

/// What [`FlakyFactory`] does with the next gain model it is asked for.
pub(super) const FLAKY_BUILDS: u8 = 0;
const FLAKY_FAILS: u8 = 1;
const FLAKY_PANICS: u8 = 2;
/// On a background thread, wait for another of these; [`FLAKY_WAITING`] tells
/// that one does.
pub(super) const FLAKY_WAITS: u8 = 3;
pub(super) const FLAKY_WAITING: u8 = 4;

/// A backend whose model build can be made to fail, to panic or to wait.
pub(super) struct FlakyFactory(pub(super) Arc<std::sync::atomic::AtomicU8>);

impl crate::plugin::PluginFactory for FlakyFactory {
    fn id(&self) -> &'static str {
        "flaky"
    }
}

impl crate::backend_registry::BackendFactory for FlakyFactory {
    fn build_plan(
        &self,
        ctx: &crate::backend_registry::BackendBuildCtx<'_>,
    ) -> Option<crate::backend_registry::BackendBuildPlan> {
        let speakers = ctx.layout.spatializable_positions().1.len();
        let mode = Arc::clone(&self.0);
        Some(crate::backend_registry::BackendBuildPlan::Dynamic(
            crate::backend_registry::DynamicBackendPlan::new("flaky", move || {
                use std::sync::atomic::Ordering::Relaxed;
                if crate::background_pool::is_background() {
                    let _ = mode.compare_exchange(FLAKY_WAITS, FLAKY_WAITING, Relaxed, Relaxed);
                    while mode.load(Relaxed) == FLAKY_WAITING {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                match mode.load(Relaxed) {
                    FLAKY_FAILS => Err(anyhow::anyhow!("no hull")),
                    FLAKY_PANICS => panic!("backend bug"),
                    _ => Ok(Box::new(CountingModel {
                        speakers,
                        calls: Arc::default(),
                    })),
                }
            }),
        ))
    }
}

/// Render a frame, which asks the band worker for the set a change needs, then
/// frames until the worker has answered.
fn settle(r: &mut SpatialRenderer, pcm: &[f32]) {
    r.render_frame(pcm, 1, &[], Vec::new(), false).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while r.speaker_stage_rebuild_pending() {
        assert!(
            std::time::Instant::now() < deadline,
            "the worker never answered"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
        r.render_frame(pcm, 1, &[], Vec::new(), false).unwrap();
    }
}

/// Builder shared by the cascaded-binaural tests: 7.1.4 main layout, same
/// arguments as the other binaural tests in this folder, evaluation mode
/// selectable (the equivalence test needs `Realtime` so VBAP is exactly
/// one-hot at a virtual speaker direction, without table interpolation).
///
/// `neutral_room` builds with an identity room mapping and no distance
/// attenuation: the cascade honours the full speaker-path options (that is
/// its point), so only under neutral settings does it collapse to the direct
/// per-object render at a virtual speaker direction.
fn build_cascade_test_renderer(eval: LiveEvaluationMode, neutral_room: bool) -> SpatialRenderer {
    build_cascade_test_renderer_on(SpeakerLayout::preset("7.1.4").unwrap(), eval, neutral_room)
}

/// [`build_cascade_test_renderer`] on another layout.
fn build_cascade_test_renderer_on(
    layout: SpeakerLayout,
    eval: LiveEvaluationMode,
    neutral_room: bool,
) -> SpatialRenderer {
    let (distance_model, room_ratio, rear, lower) = if neutral_room {
        (DistanceModel::None, [1.0f32, 1.0, 1.0], 1.0f32, 1.0f32)
    } else {
        (DistanceModel::Linear, [1.0f32, 2.0, 0.5], 2.0f32, 0.5f32)
    };
    SpatialRenderer::new(RendererSpec {
        distance_model,
        room_ratio,
        room_ratio_rear: rear,
        room_ratio_lower: lower,
        initial_evaluation_mode: eval,
        ..test_support::spec(layout)
    })
    .unwrap()
}

/// The three headphone renders: the HRTFs on their own, on virtual speakers,
/// and a room of plain impulses.
fn headphone_renderer(render: &str) -> SpatialRenderer {
    let mut impulse = vec![0.0f32; 64];
    impulse[0] = 1.0;
    headphone_renderer_in(render, impulse)
}

/// [`headphone_renderer`], its room answering with `impulse`.
fn headphone_renderer_in(render: &str, impulse: Vec<f32>) -> SpatialRenderer {
    use crate::binaural::brir::{BrirPair, BrirSet};
    let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.options.binaural_lfe_gain_db = 0.0;
        match render {
            "direct" => {}
            "cascaded" => live.binaural.mode = crate::live_params::BinauralMode::Cascaded,
            "brir" => {
                live.binaural.hrir_source =
                    crate::binaural::HrirSource::Brir("impulses (installed below)".into());
            }
            other => panic!("no headphone render named {other}"),
        }
    }
    if render == "brir" {
        let emitters: Vec<[f32; 3]> = [0.0f32, 30.0, -30.0, 90.0, -90.0, 150.0, -150.0]
            .iter()
            .map(|az| [az.to_radians().sin(), az.to_radians().cos(), 0.0])
            .collect();
        let pairs = emitters
            .iter()
            .map(|_| BrirPair {
                left: impulse.clone(),
                right: impulse.clone(),
            })
            .collect();
        let set = BrirSet::from_pairs(emitters, vec![(0.0, 0.0)], pairs);
        r.brir.install_set(std::sync::Arc::new(set), 12);
    }
    r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::LFE)]);
    r
}

/// A renderer on the 7.1.4 layout with a resident BRIR set of the 7.1
/// horizontal loudspeakers (SOFA azimuths, left positive), selected as the
/// headphone source and reported loaded the way a real load reports it.
/// Synchronous builds when `synchronous` (an offline render).
fn brir_layout_test_renderer(synchronous: bool) -> SpatialRenderer {
    brir_layout_test_renderer_on(SpeakerLayout::preset("7.1.4").unwrap(), synchronous)
}

/// [`brir_layout_test_renderer`] with another layout of the user's.
fn brir_layout_test_renderer_on(layout: SpeakerLayout, synchronous: bool) -> SpatialRenderer {
    use crate::binaural::brir_stage::test_support::synth_set;

    let mut r =
        build_cascade_test_renderer_on(layout, LiveEvaluationMode::PrecomputedCartesian, false);
    r.set_synchronous_stage_builds(synchronous);
    let path = "synthetic-7.1.sofa";
    let opts = {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.hrir_source = crate::binaural::HrirSource::Brir(path.into());
        cascade::brir_load_options(&live.binaural)
    };
    let set = synth_set(&[0.0, 30.0, -30.0, 90.0, -90.0, 135.0, -135.0], &[0.0], 400);
    r.brir.install_set_as(path, opts, set, 12);
    r
}

/// Build a 7.1.4 renderer whose first three speakers are split into distinct
/// crossover bands, so a test signal can be checked against band assignment.
fn crossover_renderer() -> SpatialRenderer {
    let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
    // speaker 0: sub (…80 Hz), speaker 1: mid (80…2000), speaker 2: top (2000…)
    layout.speakers[0].freq_low = None;
    layout.speakers[0].freq_high = Some(80.0);
    layout.speakers[1].freq_low = Some(80.0);
    layout.speakers[1].freq_high = Some(2000.0);
    layout.speakers[2].freq_low = Some(2000.0);
    layout.speakers[2].freq_high = None;
    renderer_for_layout(layout)
}

/// Build a renderer over an arbitrary layout with the same defaults as
/// [`crossover_renderer`].
fn renderer_for_layout(layout: SpeakerLayout) -> SpatialRenderer {
    try_renderer_for_layout(layout).unwrap()
}

fn try_renderer_for_layout(layout: SpeakerLayout) -> Result<SpatialRenderer> {
    SpatialRenderer::new(RendererSpec {
        vbap_position_interpolation: false,
        ..test_support::spec(layout)
    })
}

fn energy(stream: &[f32]) -> f64 {
    stream.iter().map(|&s| s as f64 * s as f64).sum()
}

/// A 7.1.4 renderer on a precomputed table, cartesian or polar. With
/// `band_limited` its first three speakers are band-limited, so objects render
/// through several crossover bands; without, through a single band. Either way
/// through the unified table (a test that wants the per-band path clears it).
/// Coarse grids: the tests that use it compare renders with each other, not
/// with a geometry.
pub(super) fn build_table_renderer(cartesian: bool, band_limited: bool) -> SpatialRenderer {
    let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
    if band_limited {
        for (sp, cutoff) in layout.speakers.iter_mut().zip([80.0, 200.0, 500.0]) {
            sp.freq_low = Some(cutoff);
        }
    }
    let (table_mode, preferred, live) = if cartesian {
        (
            VbapTableMode::Cartesian {
                x_size: 15,
                y_size: 15,
                z_size: 7,
                z_neg_size: 7,
            },
            PreferredEvaluationMode::PrecomputedCartesian,
            LiveEvaluationMode::PrecomputedCartesian,
        )
    } else {
        (
            VbapTableMode::Polar,
            PreferredEvaluationMode::PrecomputedPolar,
            LiveEvaluationMode::PrecomputedPolar,
        )
    };
    let mut r = SpatialRenderer::new(RendererSpec {
        az_res_deg: 6,
        el_res_deg: 6,
        table_mode,
        preferred_evaluation_mode: preferred,
        initial_evaluation_mode: live,
        cartesian_default_x_size: 15,
        cartesian_default_y_size: 15,
        cartesian_default_z_size: 7,
        cartesian_default_z_neg_size: 7,
        ..test_support::spec(layout)
    })
    .unwrap();
    r.prepare_speaker_stage().unwrap();
    assert!(
        r.speaker_stage.unified_table.is_some(),
        "every precomputed layout renders through the unified table"
    );
    r
}

/// Deterministic noise in `[-0.25, 0.25]`, a different block each time.
pub(super) fn noise_block(n_channels: usize, sample_length: usize, block: usize) -> Vec<f32> {
    let base = (block * sample_length * n_channels) as u32;
    (0..(sample_length * n_channels) as u32)
        .map(|i| {
            let x = (base + i).wrapping_mul(2_654_435_761) ^ 0x9E37_79B9;
            ((x >> 8) & 0xffff) as f32 / 65535.0 * 0.5 - 0.25
        })
        .collect()
}

// TODO: Add integration test with real spatial metadata
// For now, testing is done via real spatial audio content decoding
