//! `render_frame` runs on the audio thread: once warmed up it must not touch
//! the heap, with beds routed directly and objects through the crossover,
//! metered or not — metered being every frame while Studio is connected, the
//! host then handing each frame back through `recycle_frame`. Its own test
//! binary, for the counting allocator.

use bridge_api::RChannelLabel;
use renderer::backend_conformance::{CountingAllocator, count_allocations, count_heap_events};
use renderer::live_params::{
    BinauralMode, CrossoverType, LiveEvaluationMode, LiveParams, OutputMode,
    PreferredEvaluationMode, RampMode,
};
use renderer::spatial_renderer::{
    ChannelRoute, RendererSpec, SpatialChannelEvent, SpatialRenderer,
};
use renderer::spatial_vbap::{DistanceModel, VbapTableMode};
use renderer::speaker_layout::SpeakerLayout;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const BEDS: [RChannelLabel; 3] = [RChannelLabel::L, RChannelLabel::R, RChannelLabel::LFE];
const OBJECTS: usize = 6;
const CHANNELS: usize = BEDS.len() + OBJECTS;
const BLOCK: usize = 40;

/// A 7.1.4 renderer whose front speakers are band-limited, so objects go
/// through a 4-band crossover and the unified table.
fn renderer() -> SpatialRenderer {
    renderer_for(SpeakerLayout::preset("7.1.4").unwrap())
}

/// [`renderer`] on `layout`, its first three speakers band-limited.
fn renderer_for(mut layout: SpeakerLayout) -> SpatialRenderer {
    for (speaker, cutoff) in layout.speakers.iter_mut().zip([80.0, 200.0, 500.0]) {
        speaker.freq_low = Some(cutoff);
    }
    renderer_of(layout)
}

/// [`renderer`] on `layout` as it is.
fn renderer_of(layout: SpeakerLayout) -> SpatialRenderer {
    let r = SpatialRenderer::new(RendererSpec {
        speaker_layout: layout,
        sample_rate: 48_000,
        az_res_deg: 6,
        el_res_deg: 6,
        spread_resolution: 0.0,
        distance_max: 2.0,
        table_mode: VbapTableMode::Cartesian {
            x_size: 15,
            y_size: 15,
            z_size: 7,
            z_neg_size: 7,
        },
        allow_negative_z: false,
        vbap_position_interpolation: true,
        distance_model: DistanceModel::Linear,
        spread_from_distance: false,
        spread_distance_range: 1.0,
        spread_distance_curve: 1.0,
        spread_min: 0.0,
        spread_max: 1.0,
        log_object_positions: false,
        room_ratio: [1.0, 2.0, 0.5],
        room_ratio_rear: 2.0,
        room_ratio_lower: 0.5,
        room_ratio_center_blend: 0.0,
        master_gain_db: 0.0,
        auto_gain: false,
        use_loudness: false,
        distance_diffuse: false,
        distance_diffuse_threshold: 1.0,
        distance_diffuse_curve: 1.0,
        preferred_evaluation_mode: PreferredEvaluationMode::PrecomputedCartesian,
        initial_evaluation_mode: LiveEvaluationMode::PrecomputedCartesian,
        cartesian_default_x_size: 15,
        cartesian_default_y_size: 15,
        cartesian_default_z_size: 7,
        cartesian_default_z_neg_size: 7,
    })
    .unwrap();
    let routes: Vec<ChannelRoute> = BEDS.iter().map(|&l| ChannelRoute::Direct(l)).collect();
    r.configure_channel_routing(&routes);
    r
}

/// Bed gains and objects on slow circles, a new ramp every block.
fn events(block: usize, out: &mut Vec<SpatialChannelEvent>) {
    out.clear();
    out.extend((0..BEDS.len()).map(|ch| SpatialChannelEvent {
        channel_idx: ch,
        is_bed: true,
        gain_db: Some(-3.0),
        ramp_length: None,
        size: None,
        position: None,
        sample_pos: None,
        object_id: None,
    }));
    out.extend((0..OBJECTS).map(|obj| {
        let az = (obj as f64 * 53.0 + block as f64 * (0.7 + obj as f64 * 0.4)).to_radians();
        SpatialChannelEvent {
            channel_idx: BEDS.len() + obj,
            is_bed: false,
            gain_db: Some(-6.0),
            ramp_length: Some(BLOCK as u32),
            size: Some([0.0; 3]),
            position: Some([az.sin() * 0.8, az.cos() * 0.8, (obj % 3) as f64 * 0.3]),
            sample_pos: Some(0),
            object_id: None,
        }
    }));
}

/// Render `blocks` blocks the way a host does — donated sample buffer, every
/// frame handed back — and count the allocations of the last `counted`.
fn count_steady_state(
    configure: impl Fn(&mut LiveParams),
    metered: bool,
    blocks: usize,
    counted: usize,
) -> u64 {
    let r = renderer();
    configure(&mut r.renderer_control().live.write());
    count_steady_state_of(r, metered, blocks, counted)
}

/// [`count_steady_state`] on a renderer already configured.
fn count_steady_state_of(
    mut r: SpatialRenderer,
    metered: bool,
    blocks: usize,
    counted: usize,
) -> u64 {
    let speaker_gains =
        r.renderer_control().live.read().binaural.output_mode == OutputMode::SpeakerArray;
    let pcm: Vec<f32> = (0..BLOCK * CHANNELS)
        .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 16) as f32 / 65535.0 - 0.5)
        .collect();
    let mut evs = Vec::with_capacity(CHANNELS);
    let mut buf = Vec::new();
    let mut allocations = 0;
    for block in 0..blocks {
        events(block, &mut evs);
        let ((), n) = count_allocations(|| {
            let frame = r
                .render_frame(&pcm, CHANNELS, &evs, std::mem::take(&mut buf), metered)
                .unwrap();
            // Unmetered, nothing is published; metered, the speaker path
            // publishes each object's gains (the headphone path has none).
            if !metered || speaker_gains {
                assert_eq!(frame.object_gains.is_empty(), !metered);
            }
            if !speaker_gains {
                assert_eq!(
                    frame.samples.len(),
                    BLOCK * 2,
                    "two ears: the headphone path ran"
                );
            }
            buf = r.recycle_frame(frame);
        });
        if block >= blocks - counted {
            allocations += n;
        }
    }
    allocations
}

/// How long a test waits for what a background thread is to deliver before
/// it fails. No wait in this file is shorter, or counted in rendered blocks:
/// the correction's worker and its reclaimer run in the idle scheduling
/// class, which a machine busy with the other tests (or a CI runner with
/// other work) may leave without a core for seconds on end, and a shorter
/// wait fails there with nothing wrong.
const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(600);

/// A measurement lease, and a signal deadline, that no test outlives: what
/// a test of these expects never depends on how fast its blocks render.
const NEVER: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Fails the test once a wait has lasted [`HANG_GUARD`].
struct HangGuard {
    what: &'static str,
    since: std::time::Instant,
}

impl HangGuard {
    fn new(what: &'static str) -> Self {
        Self {
            what,
            since: std::time::Instant::now(),
        }
    }

    fn check(&self) {
        assert!(
            self.since.elapsed() < HANG_GUARD,
            "still waiting after {HANG_GUARD:?}: {}",
            self.what
        );
    }
}

/// A host rendering metered block after block while a change makes its way
/// through the background threads.
struct Host {
    pcm: Vec<f32>,
    evs: Vec<SpatialChannelEvent>,
    buf: Vec<f32>,
    block: usize,
    /// The channels it feeds, the first of [`CHANNELS`].
    channels: usize,
    /// It meters one block in so many.
    meters_every: usize,
}

impl Host {
    fn new() -> Self {
        Self {
            pcm: (0..BLOCK * CHANNELS)
                .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 16) as f32 / 65535.0 - 0.5)
                .collect(),
            evs: Vec::with_capacity(CHANNELS),
            buf: Vec::new(),
            block: 0,
            channels: CHANNELS,
            meters_every: 1,
        }
    }

    /// Render until `done` holds, and `min_blocks` blocks at least: every
    /// block there is until then, however long the background threads take,
    /// so what the render thread does when their work lands is always
    /// inside the count. Returns the render thread's allocations and
    /// deallocations.
    fn render_until(
        &mut self,
        r: &mut SpatialRenderer,
        min_blocks: usize,
        what: &'static str,
        done: &dyn Fn(&SpatialRenderer) -> bool,
    ) -> u64 {
        let guard = HangGuard::new(what);
        let mut heap = 0;
        let mut rendered = 0usize;
        loop {
            events(self.block, &mut self.evs);
            self.evs.retain(|event| event.channel_idx < self.channels);
            let metered = self.block.is_multiple_of(self.meters_every);
            self.block += 1;
            let ((), allocs, frees) = count_heap_events(|| {
                let frame = r
                    .render_frame(
                        &self.pcm[..BLOCK * self.channels],
                        self.channels,
                        &self.evs,
                        std::mem::take(&mut self.buf),
                        metered,
                    )
                    .unwrap();
                self.buf = r.recycle_frame(frame);
            });
            heap += allocs + frees;
            rendered += 1;
            if rendered >= min_blocks && done(r) {
                return heap;
            }
            // Leave the background threads a core, were this the only one.
            if rendered.is_multiple_of(20) {
                std::thread::sleep(std::time::Duration::from_millis(1));
                guard.check();
            }
        }
    }
}

/// A backend whose models the band worker waits for, or fails to get.
struct Door(std::sync::Arc<std::sync::atomic::AtomicU8>);

const OPEN: u8 = 0;
const SHUT: u8 = 1;
/// Shut, with the band worker at it.
const WAITED_AT: u8 = 2;
const FAILS: u8 = 3;

impl renderer::plugin::PluginFactory for Door {
    fn id(&self) -> &'static str {
        "door"
    }
}

impl renderer::backend_registry::BackendFactory for Door {
    fn build_plan(
        &self,
        ctx: &renderer::backend_registry::BackendBuildCtx<'_>,
    ) -> Option<renderer::backend_registry::BackendBuildPlan> {
        use renderer::backend_registry::{BackendBuildPlan, DynamicBackendPlan};
        use std::sync::atomic::Ordering::Relaxed;
        let speakers = ctx.layout.spatializable_positions().1.len();
        let door = std::sync::Arc::clone(&self.0);
        let build = move || -> anyhow::Result<Box<dyn renderer::render_backend::GainModel>> {
            if std::thread::current().name() == Some("speaker-band-worker") {
                let _ = door.compare_exchange(SHUT, WAITED_AT, Relaxed, Relaxed);
                let guard = HangGuard::new("the door");
                while door.load(Relaxed) == WAITED_AT {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    guard.check();
                }
                anyhow::ensure!(door.load(Relaxed) != FAILS, "no model");
            }
            Ok(Box::new(EqualGains(speakers)))
        };
        Some(BackendBuildPlan::Dynamic(DynamicBackendPlan::new(
            "door", build,
        )))
    }
}

/// The same gain on every speaker.
struct EqualGains(usize);

impl renderer::render_backend::GainModel for EqualGains {
    fn backend_id(&self) -> &'static str {
        "door"
    }
    fn backend_label(&self) -> &'static str {
        "door"
    }
    fn capabilities(&self) -> renderer::render_backend::BackendCapabilities {
        renderer::render_backend::BackendCapabilities {
            supports_realtime: true,
            supports_precomputed_cartesian: true,
            ..Default::default()
        }
    }
    fn speaker_count(&self) -> usize {
        self.0
    }
    fn compute_gains(
        &self,
        _req: &renderer::render_backend::RenderRequest,
        _scratch: &mut renderer::render_backend::GainScratch,
        gains: &mut [f32],
    ) {
        gains.fill(1.0 / (self.0 as f32).sqrt());
    }
    fn save_to_file(&self, _: &std::path::Path, _: &SpeakerLayout) -> anyhow::Result<()> {
        Ok(())
    }
}

/// More changes than the band worker's queue holds while it is held up on a
/// build, then builds that fail and are forgotten: the render thread asks,
/// is refused, takes and hands back without a heap event, and ends on the
/// bands last wanted.
#[test]
fn a_held_up_or_failing_band_worker_keeps_the_render_thread_off_the_heap() {
    use renderer::stage_worker::REQUEST_CAPACITY;
    use std::sync::atomic::Ordering::Relaxed;
    let mut r = renderer();
    let control = r.renderer_control();
    let door = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(OPEN));
    control.register_backend(Box::new(Door(std::sync::Arc::clone(&door))));
    {
        let mut live = control.live.write();
        live.backend_id = "door".to_string();
        live.options.crossover_type = CrossoverType::Fir;
    }
    let republish = || {
        control.bump_geometry_generation();
        let topology = control
            .prepare_topology_rebuild()
            .unwrap()
            .build_topology_reusing(Some(&control.active_topology()))
            .unwrap();
        control.publish_topology(topology);
    };
    let ratio = |ratio: f32| {
        control.live.write().options.crossover_fir_transition_ratio = ratio;
    };
    let mut host = Host::new();
    let settled = |r: &SpatialRenderer| !r.speaker_stage_rebuild_pending();
    republish();
    host.render_until(&mut r, 400, "warm-up", &settled);
    let builds = r.speaker_stage_builds();

    door.store(SHUT, Relaxed);
    republish();
    let mut heap = host.render_until(&mut r, 1, "the worker at the door", &|_| {
        door.load(Relaxed) == WAITED_AT
    });
    for change in 0..REQUEST_CAPACITY + 50 {
        ratio(0.5 + 0.001 * change as f32);
        heap += host.render_until(&mut r, 1, "a change", &|_| true);
    }
    assert_eq!(heap, 0, "asking a worker held up");
    assert!(r.speaker_stage_rebuild_pending());
    assert_eq!(r.speaker_stage_builds(), builds);
    door.store(OPEN, Relaxed);
    let heap = host.render_until(&mut r, 1, "the last bands wanted", &settled);
    assert_eq!(heap, 0, "the held up builds landing");
    assert_eq!(r.speaker_stage_builds(), builds + 1);
    assert!(!r.speaker_stage_rebuild_failed());

    for round in 0..20 {
        door.store(FAILS, Relaxed);
        republish();
        let heap = host.render_until(&mut r, 1, "a failure", &|r| {
            r.speaker_stage_rebuild_failed()
        });
        assert_eq!(heap, 0, "round {round}: a failure landing");
        door.store(OPEN, Relaxed);
        republish();
        let heap = host.render_until(&mut r, 1, "a success", &settled);
        assert_eq!(heap, 0, "round {round}: a failure forgotten");
        assert!(!r.speaker_stage_rebuild_failed());
    }
}

/// Change the topology repeatedly with a running FIR bank. Count requests,
/// the blocks waiting for the worker and the handoffs, including retirement.
#[test]
fn live_fir_topology_swaps_keep_the_render_thread_off_the_heap() {
    let mut r = renderer();
    let control = r.renderer_control();
    control.live.write().options.crossover_type = CrossoverType::Fir;
    let mut host = Host::new();
    host.render_until(&mut r, 128, "FIR warm-up", &|r| {
        r.output_latency_samples() > 0
    });
    // Enough request/retire pairs to cross a queue segment in the old path.
    for _ in 0..18 {
        control.bump_geometry_generation();
        let topology = control
            .prepare_topology_rebuild()
            .unwrap()
            .build_topology_reusing(Some(&control.active_topology()))
            .unwrap();
        let before = r.speaker_stage_builds();
        control.publish_topology(topology);
        let events = host.render_until(&mut r, 1, "FIR handoff", &|r| {
            r.speaker_stage_builds() != before
        });
        assert_eq!(events, 0, "heap events during FIR topology change");
    }
}

#[test]
fn a_warmed_up_render_does_not_allocate() {
    let (_, counted) = count_allocations(|| vec![0u8; 16]);
    assert_eq!(counted, 1, "the counting allocator is the global one");

    for crossover in [CrossoverType::Lr4, CrossoverType::Fir] {
        for ramp_mode in [RampMode::Frame, RampMode::Sample, RampMode::Interp] {
            for metered in [false, true] {
                // The FIR bank works in 1024-sample bursts: count well past a
                // few of them.
                let configure = |live: &mut LiveParams| {
                    live.options.crossover_type = crossover;
                    live.options.ramp_mode = ramp_mode;
                };
                let allocations = count_steady_state(configure, metered, 400, 200);
                assert_eq!(
                    allocations, 0,
                    "{crossover:?}, {ramp_mode:?}, metered {metered}: {allocations} allocation(s) \
                     in 200 warmed-up blocks"
                );
            }
        }
    }
}

/// The gain models that compute live without allocating, each with the
/// spread its objects pan with: VBAP and the volumetric model built on it pan
/// a spread source as a cloud of directions, on more working memory than a
/// point source. Not those two under `saf_vbap`: SAF allocates the gains it
/// returns, and its layout is rebuilt on every call.
const REALTIME_MODELS: &[(&str, f32)] = &[
    ("barycenter", 0.0),
    #[cfg(not(feature = "saf_vbap"))]
    ("vbap", 0.0),
    #[cfg(not(feature = "saf_vbap"))]
    ("vbap", 0.3),
    #[cfg(not(feature = "saf_vbap"))]
    ("volumetric", 0.0),
    #[cfg(not(feature = "saf_vbap"))]
    ("volumetric", 0.3),
];

/// Gains computed live (`Realtime` evaluation) by a model that needs working
/// memory besides the gains it writes: the barycenter solver's arrays, the
/// gain row over VBAP's effective speakers (virtual ones included) with its
/// out-of-hull fold and spread cloud, the volumetric model's central
/// distribution, and the mirror image's gains of the distance-diffuse stage
/// wrapped around each. All are sized for the layout when the stage's bands
/// are built and handed back on every call, so the render thread allocates
/// nothing for them.
#[test]
fn a_warmed_up_realtime_render_does_not_allocate() {
    for &(backend, spread) in REALTIME_MODELS {
        for crossover in [CrossoverType::Lr4, CrossoverType::Fir] {
            for ramp_mode in [RampMode::Frame, RampMode::Sample, RampMode::Interp] {
                let configure = |live: &mut LiveParams| {
                    live.options.crossover_type = crossover;
                    live.options.ramp_mode = ramp_mode;
                    live.use_distance_diffuse = true;
                    live.spread_min = spread;
                    live.backend_id = backend.to_string();
                    live.set_evaluation_mode(LiveEvaluationMode::Realtime);
                };
                let r = renderer();
                configure(&mut r.renderer_control().live.write());
                let control = r.renderer_control();
                let topology = control
                    .prepare_topology_rebuild()
                    .expect("rebuild plan")
                    .build_topology()
                    .expect("realtime topology");
                assert_eq!(topology.backend.backend_id(), backend);
                control.publish_topology(topology);
                let allocations = count_steady_state_of(r, false, 400, 200);
                assert_eq!(
                    allocations, 0,
                    "{backend}, spread {spread}, {crossover:?}, {ramp_mode:?}: {allocations} \
                     allocation(s) in 200 warmed-up blocks"
                );
            }
        }
    }
}

/// The same contract on the models themselves, without a renderer around
/// them: `compute_gains` on the scratch the model made allocates nothing,
/// whatever the out-of-hull mode folds or downmixes, on a layout closed by
/// virtual poles as on one with height speakers, for a point source and for
/// a spread one. The native panner's contract: under `saf_vbap` the gains
/// come from SAF, which allocates them.
#[cfg(not(feature = "saf_vbap"))]
#[test]
fn the_vbap_models_compute_gains_without_allocating() {
    use renderer::backend_conformance::{ConformanceOptions, ZeroAllocReport, check_zero_alloc};
    use renderer::render_backend::{
        CentralDistribution, GainModel, VbapBackend, VbapSpreadParams, VolumetricBackend,
        VolumetricParams,
    };
    use renderer::spatial_vbap::{OutOfHullMode, VbapPanner};

    let modes = [
        OutOfHullMode::Fade,
        OutOfHullMode::default(),
        OutOfHullMode::VirtualPoles,
    ];
    for preset in ["5.1", "7.1.4"] {
        let layout = SpeakerLayout::preset(preset).unwrap();
        let dirs = layout
            .spatializable_positions_for_room([1.0; 3], 1.0, 1.0, 0.0)
            .0;
        let radii = layout.spatializable_radii_for_room([1.0; 3], 1.0, 1.0, 0.0);
        for mode in modes {
            for negative_z in [false, true] {
                for spread_min in [0.0, 0.3] {
                    let vbap = || {
                        let panner = VbapPanner::new(&dirs, 1, 1, 0.0, mode)
                            .expect("panner")
                            .with_negative_z(negative_z);
                        let spread = VbapSpreadParams {
                            spread_min,
                            ..Default::default()
                        };
                        VbapBackend::new(panner, spread)
                    };
                    let volumetric = |central| {
                        let params = VolumetricParams {
                            central,
                            ..Default::default()
                        };
                        VolumetricBackend::new(vbap(), &dirs, &radii, params).expect("volumetric")
                    };
                    let models: [Box<dyn GainModel>; 3] = [
                        Box::new(vbap()),
                        Box::new(volumetric(CentralDistribution::Antipode)),
                        Box::new(volumetric(CentralDistribution::Uniform)),
                    ];
                    for model in models {
                        let report = check_zero_alloc(&*model, &ConformanceOptions::default());
                        assert!(
                            matches!(report, ZeroAllocReport::Ran { allocations: 0 }),
                            "{} on {preset}, {mode:?}, negative z {negative_z}, spread \
                             {spread_min}: compute_gains allocated",
                            model.backend_id()
                        );
                    }
                }
            }
        }
    }
}

/// Nothing in a block is sized by a fixed speaker count: a dome of 128
/// speakers, from tables and from gains computed live, metered or not, is as
/// free of allocations once warmed up as a 7.1.4.
#[test]
fn a_warmed_up_render_on_128_speakers_does_not_allocate() {
    let dome = || renderer_for(renderer::test_support::dome_layout(128));
    for ramp_mode in [RampMode::Frame, RampMode::Sample, RampMode::Interp] {
        for metered in [false, true] {
            let r = dome();
            let control = r.renderer_control();
            {
                let mut live = control.live.write();
                live.options.crossover_type = CrossoverType::Fir;
                live.options.ramp_mode = ramp_mode;
            }
            let allocations = count_steady_state_of(r, metered, 240, 120);
            assert_eq!(
                allocations, 0,
                "tables, {ramp_mode:?}, metered {metered}: {allocations} allocation(s) in 120 \
                 warmed-up blocks"
            );
        }

        for &(backend, spread) in REALTIME_MODELS {
            let r = dome();
            let control = r.renderer_control();
            {
                let mut live = control.live.write();
                live.options.crossover_type = CrossoverType::Lr4;
                live.options.ramp_mode = ramp_mode;
                live.spread_min = spread;
                live.backend_id = backend.to_string();
                live.set_evaluation_mode(LiveEvaluationMode::Realtime);
            }
            let topology = control
                .prepare_topology_rebuild()
                .expect("rebuild plan")
                .build_topology()
                .expect("realtime topology");
            assert_eq!(topology.backend.backend_id(), backend);
            control.publish_topology(topology);
            let allocations = count_steady_state_of(r, false, 240, 120);
            assert_eq!(
                allocations, 0,
                "realtime {backend}, spread {spread}, {ramp_mode:?}: {allocations} \
                 allocation(s) in 120 warmed-up blocks"
            );
        }
    }
}

/// The headphone path on the audio thread: per-object HRIRs (`Direct`) and
/// the virtual-room cascade, with the early reflections and the late reverb
/// on, objects moving every block. The HRIR builds a direction change asks
/// for run on worker threads; the count is the render thread's own.
#[test]
fn a_warmed_up_binaural_render_does_not_allocate() {
    for mode in [BinauralMode::Direct, BinauralMode::Cascaded] {
        for metered in [false, true] {
            let configure = |live: &mut LiveParams| {
                live.binaural.output_mode = OutputMode::Binaural;
                live.binaural.mode = mode;
                live.binaural.reflections.enabled = true;
                live.binaural.reverb.enabled = true;
            };
            let allocations = count_steady_state(configure, metered, 400, 200);
            assert_eq!(
                allocations, 0,
                "binaural {mode:?}, metered {metered}: {allocations} allocation(s) in 200 \
                 warmed-up blocks"
            );
        }
    }
}

/// The HRIR grid changed on a running headphone render, its worker building
/// as a live host has it: a parametric set, files that cannot be read (the
/// fallback to the embedded set), the same file read again, and bursts of a
/// change per block, whose requests are superseded or refused when the
/// worker is slower than that. The render thread copies each source, takes the grids and
/// lets go of what they replace without a heap event.
#[test]
fn hrir_grid_swaps_do_not_touch_the_heap_of_the_render_thread() {
    use renderer::binaural::HrirSource;
    use std::sync::atomic::Ordering;
    let mut r = renderer();
    let control = r.renderer_control();
    control.live.write().binaural.output_mode = OutputMode::Binaural;
    let mut host = Host::new();
    host.render_until(&mut r, 400, "warm-up", &|_| true);
    let select = |source: HrirSource| control.live.write().binaural.hrir_source = source;
    let file = |name: String| HrirSource::Sofa(name.into());
    for round in 0..2 {
        let steps = [
            HrirSource::Synthetic,
            file(format!("/nonexistent/{round}.sofa")),
            HrirSource::SafKemar,
        ];
        for source in steps {
            select(source.clone());
            let events =
                host.render_until(&mut r, 1, "HRIR swap", &|r| !r.binaural_rebuild_pending());
            assert_eq!(events, 0, "heap events on the way to {source:?}");
            assert_eq!(control.binaural_hrir_status().requested, source);
        }
        // The worker drops a superseded request, and the live parameters
        // have moved on: the render thread may then be the last to hold the
        // file it replaces.
        for change in 0..12 {
            select(file(format!("/nonexistent/{round}-{change}.sofa")));
            let events = host.render_until(&mut r, 1, "one block", &|_| true);
            assert_eq!(events, 0, "heap events on change {change} of a burst");
            if change % 2 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        control.hrir_file_generation.fetch_add(1, Ordering::Release);
        let events = host.render_until(&mut r, 1, "the last of a burst", &|r| {
            !r.binaural_rebuild_pending()
        });
        assert_eq!(events, 0, "heap events at the end of a burst");
    }
}

#[cfg(feature = "sofa")]
fn sofa_fixture(name: &str) -> std::sync::Arc<str> {
    format!("{}/tests/sofa/{name}", env!("CARGO_MANIFEST_DIR")).into()
}

/// The BRIR stage under a turning head and changing files, its worker
/// building as a live host has it: every orientation bank and every set that
/// lands, the tail segments following, a file that cannot be read, the same
/// file read again and a cleared history. The render thread asks, takes and
/// hands back without a heap event.
#[cfg(feature = "sofa")]
#[test]
fn brir_bank_and_set_swaps_do_not_touch_the_heap_of_the_render_thread() {
    use renderer::binaural::brir::BrirLoadOptions;
    use renderer::binaural::{BrirStage, ChannelFeed, HeadPose};
    use std::sync::atomic::{AtomicUsize, Ordering};
    const FRAME: usize = 40;
    // Sixteen times the files' own rate: resampled to it, their responses
    // are long enough for two tail segments, of 512 and 2048 samples.
    const RATE: u32 = 768_000;
    const TAIL_PERIOD_FRAMES: usize = 2048usize.div_ceil(FRAME);
    let positions = [[-0.5, 1.0, 0.0], [0.5, 1.0, 0.0], [0.0, 1.0, 0.0]];
    let feed = [
        ChannelFeed::Spatialized,
        ChannelFeed::Spatialized,
        ChannelFeed::Lfe,
    ];
    let pcm: Vec<f32> = (0..FRAME * 3)
        .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 16) as f32 / 65535.0 - 0.5)
        .collect();
    let opts = BrirLoadOptions::default();
    let mut out = vec![0.0f32; 2 * FRAME];
    // Frames until `done`, and `min_frames` at least; the heap events.
    let mut render_until = |stage: &mut BrirStage,
                            file: (&std::sync::Arc<str>, u64),
                            yaw: f32,
                            min_frames: usize,
                            what: &'static str,
                            done: &dyn Fn(&BrirStage) -> bool| {
        let guard = HangGuard::new(what);
        let head = HeadPose::from_euler_deg(yaw, 0.0, 0.0);
        let mut heap = 0;
        for frame in 1.. {
            let ((), allocs, frees) = count_heap_events(|| {
                stage.ensure_loaded(file.0, &opts, file.1, positions.len());
                stage.configure_buses(&positions, &feed, 1);
                stage.render_frame(&pcm, positions.len(), FRAME, head, &mut out);
            });
            heap += allocs + frees;
            if frame >= min_frames && done(stage) {
                break;
            }
            if frame % 20 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
                guard.check();
            }
        }
        heap
    };

    let turning = sofa_fixture("rows_multispeaker_brir.sofa");
    let still = sofa_fixture("chunked_multispeaker_brir.sofa");
    let missing: std::sync::Arc<str> = "/nonexistent/room.sofa".into();
    let failed = std::sync::Arc::new(AtomicUsize::new(0));
    let mut stage = BrirStage::with_status_sink(RATE, {
        let failed = std::sync::Arc::clone(&failed);
        std::sync::Arc::new(move |status| {
            if status.error.is_some() {
                failed.fetch_add(1, Ordering::Release);
            }
        })
    });
    let heap = render_until(&mut stage, (&turning, 0), 0.0, 1, "first set", &|s| {
        s.is_ready()
    });
    assert_eq!(heap, 0, "the first set landing");

    let set = std::sync::Arc::clone(stage.set().expect("resident"));
    assert!(
        set.max_taps() > 2 * 2048 - 128 + 6 * 512,
        "two tail segments"
    );
    let orientations = set.orientations().to_vec();
    drop(set);
    assert_eq!(orientations.len(), 7);
    // Some of the banks play until every tail segment has moved on to them,
    // the others are replaced, or the history cleared, before that.
    for turn in 0..45 {
        let wanted = (turn * 3 + 1) % orientations.len();
        let (yaw, _) = orientations[wanted];
        let before = stage.bank_orientation();
        if turn > 0 {
            assert_ne!(before, Some(wanted), "turn {turn} moves the head");
        }
        let frames = if turn % 5 == 3 {
            3 * TAIL_PERIOD_FRAMES
        } else {
            1
        };
        let heap = render_until(&mut stage, (&turning, 0), yaw, frames, "a bank", &|s| {
            s.bank_orientation() == Some(wanted)
        });
        assert_eq!(heap, 0, "turn {turn}");
        if turn % 10 == 0 {
            let ((), allocs, frees) = count_heap_events(|| stage.clear_history());
            assert_eq!((allocs, frees), (0, 0), "clearing after a swap");
        }
    }

    for round in 1..=12 {
        for file in [(&still, round), (&turning, round)] {
            let generation = stage.set_generation();
            // A file that cannot be read in between ends the set playing.
            let failures = failed.load(Ordering::Acquire);
            let heap = render_until(&mut stage, (&missing, round), 20.0, 5, "no set", &|s| {
                !s.is_ready()
            });
            assert_eq!(heap, 0, "round {round}: a missing file");
            assert_eq!(failed.load(Ordering::Acquire), failures + 1);
            assert_eq!(stage.set_generation(), generation);
            let heap = render_until(&mut stage, file, 20.0, 1, "a set", &|s| {
                s.set_generation() != generation
            });
            assert_eq!(heap, 0, "round {round}: a set landing");
        }
    }
}

/// The same under the whole renderer, the head turning on every block: the
/// virtual speakers feed the room response, and nothing on the way touches
/// the heap.
#[cfg(feature = "sofa")]
#[test]
fn a_tracked_room_response_render_does_not_touch_the_heap() {
    use renderer::binaural::{HeadPose, HrirSource};
    let mut r = renderer();
    let control = r.renderer_control();
    {
        let mut live = control.live.write();
        live.binaural.output_mode = OutputMode::Binaural;
        live.binaural.hrir_source = HrirSource::Brir(sofa_fixture("rows_multispeaker_brir.sofa"));
        live.binaural.brir.head_tracking = Some(true);
    }
    let mut host = Host::new();
    // Until the set is resident and its loudspeakers are the layout.
    host.render_until(&mut r, 1, "the set and its layout", &|r| {
        control.active_topology().brir_layout && !r.speaker_stage_rebuild_pending()
    });
    // The bands of that layout are asked for on the next frame.
    host.render_until(&mut r, 400, "warm-up", &|r| {
        !r.speaker_stage_rebuild_pending()
    });
    let front = r.brir_bank_orientation();
    assert!(front.is_some());
    let mut heap = 0;
    for block in 0..600 {
        let yaw = 30.0 * (block as f32 * 0.05).sin();
        control.live.write().binaural.head_pose = HeadPose::from_euler_deg(yaw, 0.0, 0.0);
        heap += host.render_until(&mut r, 1, "a block", &|_| true);
        if block % 10 == 0 {
            // Time for the worker to deliver a bank now and then.
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    assert_eq!(heap, 0);
    // The banks do land: that of the front, then another for a head turned
    // aside.
    for (yaw, ahead) in [(0.0, true), (-30.0, false)] {
        control.live.write().binaural.head_pose = HeadPose::from_euler_deg(yaw, 0.0, 0.0);
        let heap = host.render_until(&mut r, 1, "the bank", &|r| {
            (r.brir_bank_orientation() == front) == ahead
        });
        assert_eq!(heap, 0, "head at {yaw} degrees");
    }
}

/// A room response selected on a running headphone render and left again, or
/// left first by a render that started in it: the layout panned onto changes
/// each time, with its bands, its virtual speakers and the crossover (the
/// room has none). So does a room file that cannot be read, chosen while in
/// the room. On headphones already rendered through virtual speakers, none of
/// it touches the heap from the selection on.
#[cfg(feature = "sofa")]
#[test]
fn a_room_taken_and_left_keeps_the_render_thread_off_the_heap() {
    use renderer::binaural::HrirSource;
    for (crossover, starts_in_room) in [
        (Some(CrossoverType::Lr4), false),
        (Some(CrossoverType::Fir), true),
        (None, false),
    ] {
        let mut r = match crossover {
            Some(_) => renderer(),
            None => renderer_of(SpeakerLayout::preset("7.1.4").unwrap()),
        };
        let control = r.renderer_control();
        let select = |in_room: bool| {
            control.live.write().binaural.hrir_source = if in_room {
                HrirSource::Brir(sofa_fixture("rows_multispeaker_brir.sofa"))
            } else {
                HrirSource::SafKemar
            };
        };
        {
            let mut live = control.live.write();
            live.binaural.output_mode = OutputMode::Binaural;
            live.binaural.mode = BinauralMode::Cascaded;
            live.options.crossover_type = crossover.unwrap_or(CrossoverType::Lr4);
        }
        select(starts_in_room);
        let mut host = Host::new();
        let settled = |r: &SpatialRenderer| {
            !r.speaker_stage_rebuild_pending() && !r.binaural_rebuild_pending()
        };
        host.render_until(&mut r, 1, "the first layout", &|_| {
            control.active_topology().brir_layout == starts_in_room
        });
        host.render_until(&mut r, 400, "warm-up", &settled);
        let mut in_room = starts_in_room;
        for change in 0..3 {
            in_room = !in_room;
            let builds = r.speaker_stage_builds();
            select(in_room);
            let mut heap = host.render_until(&mut r, 1, "the layout and its bands", &|r| {
                control.active_topology().brir_layout == in_room
                    && r.speaker_stage_builds() != builds
            });
            heap += host.render_until(&mut r, 100, "its first blocks", &settled);
            assert_eq!(
                heap, 0,
                "{crossover:?}, started in the room {starts_in_room}, change {change}"
            );
        }
        if !in_room {
            select(true);
            host.render_until(&mut r, 1, "the room again", &|r| {
                r.brir_bank_orientation().is_some() && control.active_topology().brir_layout
            });
            host.render_until(&mut r, 100, "its first blocks", &settled);
        }
        control.live.write().binaural.hrir_source =
            HrirSource::Brir("/nonexistent/room.sofa".into());
        let mut heap = host.render_until(&mut r, 1, "the room given up", &|r| {
            r.brir_bank_orientation().is_none() && !control.active_topology().brir_layout
        });
        heap += host.render_until(&mut r, 100, "its first blocks", &settled);
        assert_eq!(heap, 0, "{crossover:?}: a room that cannot be read");
    }
}

/// Give the first speakers these bass limits, and the others none: the heap
/// events of the render thread until their bands play, and over 100 blocks on.
fn limit_bass(r: &mut SpatialRenderer, host: &mut Host, cutoffs: &[f32]) -> u64 {
    let control = r.renderer_control();
    control.with_editable_layout(|layout| {
        for (i, speaker) in layout.speakers.iter_mut().enumerate() {
            speaker.freq_low = cutoffs.get(i).copied();
        }
    });
    control.bump_geometry_generation();
    let topology = control
        .prepare_topology_rebuild()
        .expect("plan")
        .build_topology_reusing(Some(&control.active_topology()))
        .expect("topology");
    let builds = r.speaker_stage_builds();
    control.publish_topology(topology);
    host.render_until(r, 1, "the bands", &|r| r.speaker_stage_builds() != builds)
        + host.render_until(r, 100, "their first blocks", &|_| true)
}

/// A host that meters some blocks and not others, as when a client comes and
/// goes: the metering lists wait for the next metered block, crossover or not.
#[test]
fn blocks_metered_now_and_then_stay_off_the_heap() {
    let mut r = renderer();
    let mut host = Host::new();
    host.render_until(&mut r, 400, "warm-up", &|r| {
        !r.speaker_stage_rebuild_pending()
    });
    host.meters_every = 3;
    let heap = host.render_until(&mut r, 100, "with a crossover", &|_| true);
    assert_eq!(heap, 0, "with a crossover");
    for cutoffs in [&[][..], &[80.0]] {
        let heap = limit_bass(&mut r, &mut host, cutoffs);
        assert_eq!(heap, 0, "bass limits {cutoffs:?}");
    }
}

/// Position interpolation switched back on after a layout change made without
/// it: it changes with no new bands, so theirs have the room it needs.
#[test]
fn interpolation_back_on_after_a_layout_change_stays_off_the_heap() {
    for ramp in [RampMode::Off, RampMode::Sample] {
        let mut r = renderer();
        let control = r.renderer_control();
        control.live.write().options.ramp_mode = ramp;
        let mut host = Host::new();
        host.render_until(&mut r, 400, "warm-up", &|r| {
            !r.speaker_stage_rebuild_pending()
        });
        control.live.write().evaluation.position_interpolation = false;
        let mut heap = host.render_until(&mut r, 100, "the nearest cells", &|_| true);
        heap += limit_bass(&mut r, &mut host, &[90.0]);
        control.live.write().evaluation.position_interpolation = true;
        heap += host.render_until(&mut r, 100, "interpolation", &|_| true);
        assert_eq!(heap, 0, "{ramp:?}");
    }
}

/// An object routed straight to a speaker, then an object again, the layout
/// having changed in between: the routing brings no new bands either.
#[test]
fn a_channel_that_is_an_object_again_after_a_layout_change_stays_off_the_heap() {
    let mut r = renderer_of(SpeakerLayout::preset("7.1.4").unwrap());
    let object = BEDS.len() + 1;
    let route = |r: &SpatialRenderer, last: ChannelRoute| {
        let mut routes = BEDS.map(ChannelRoute::Direct).to_vec();
        routes.resize(object, ChannelRoute::Virtual);
        routes.push(last);
        r.configure_channel_routing(&routes);
    };
    // Unmetered: the lists of a metered block follow its object count.
    let mut host = Host::new();
    host.meters_every = usize::MAX;
    host.block = 1;
    host.render_until(&mut r, 400, "warm-up", &|r| {
        !r.speaker_stage_rebuild_pending()
    });
    route(&r, ChannelRoute::Direct(RChannelLabel::C));
    let mut heap = host.render_until(&mut r, 100, "the speaker", &|_| true);
    heap += limit_bass(&mut r, &mut host, &[]);
    route(&r, ChannelRoute::Virtual);
    heap += host.render_until(&mut r, 100, "the object", &|_| true);
    assert_eq!(heap, 0);
}

/// The channels of a stream in any order, its LFE among the objects: the
/// delay that keeps it in step with a linear-phase crossover comes with the
/// bands like the objects' filter memory.
#[test]
fn a_direct_channel_among_the_objects_is_ready_for_a_new_crossover() {
    let mut r = renderer();
    let mut routes = [ChannelRoute::Virtual; 6];
    routes[3] = ChannelRoute::Direct(RChannelLabel::LFE);
    r.configure_channel_routing(&routes);
    r.renderer_control().live.write().options.crossover_type = CrossoverType::Fir;
    let mut host = Host::new();
    host.render_until(&mut r, 400, "warm-up", &|r| {
        !r.speaker_stage_rebuild_pending()
    });
    for cutoffs in [&[90.0][..], &[70.0, 250.0]] {
        let heap = limit_bass(&mut r, &mut host, cutoffs);
        assert_eq!(heap, 0, "bass limits {cutoffs:?}");
    }
}

/// Objects gone from the stream when the layout changes find their memory
/// when they come back.
#[test]
fn objects_that_come_back_after_a_layout_change_stay_off_the_heap() {
    for engine in [CrossoverType::Lr4, CrossoverType::Fir] {
        let mut r = renderer();
        r.renderer_control().live.write().options.crossover_type = engine;
        // Unmetered: the lists of a metered block follow its channel count.
        let mut host = Host::new();
        host.meters_every = usize::MAX;
        host.block = 1;
        host.render_until(&mut r, 400, "warm-up", &|r| {
            !r.speaker_stage_rebuild_pending()
        });
        host.channels = BEDS.len();
        let mut heap = limit_bass(&mut r, &mut host, &[90.0, 250.0]);
        host.channels = CHANNELS;
        heap += host.render_until(&mut r, 100, "the objects", &|_| true);
        assert_eq!(heap, 0, "{engine:?}");
    }
}

/// The filter memory of a finished object test goes with the bands it was
/// for, to be freed elsewhere.
#[test]
fn a_finished_object_test_leaves_nothing_to_free_here() {
    use renderer::live_params::{ObjectTest, ObjectTestSignal, TestIsolation};
    let mut r = renderer();
    let control = r.renderer_control();
    let mut host = Host::new();
    host.render_until(&mut r, 400, "warm-up", &|r| {
        !r.speaker_stage_rebuild_pending()
    });
    control.live.write().object_test = Some(ObjectTest {
        position: [0.5, 0.5, 0.0],
        size: [0.0; 3],
        level: 0.5,
        isolation: TestIsolation::default(),
        signal: ObjectTestSignal::default(),
    });
    host.render_until(&mut r, 100, "the test", &|_| true);
    control.live.write().object_test = None;
    host.render_until(&mut r, 100, "its end", &|_| true);
    let heap = limit_bass(&mut r, &mut host, &[90.0]);
    assert_eq!(heap, 0);
}

/// A room response picked on headphones that render every object directly,
/// the default: the virtual room it brings makes its own small buffers the
/// first time a session enters it, and a crossover adds nothing to them, its
/// large filter memory least of all. From then on, nothing.
#[cfg(feature = "sofa")]
#[test]
fn a_room_picked_from_direct_headphones_finds_the_crossover_ready() {
    use renderer::binaural::HrirSource;
    let entering = |mut r: SpatialRenderer| {
        let control = r.renderer_control();
        {
            let mut live = control.live.write();
            live.binaural.output_mode = OutputMode::Binaural;
            live.binaural.mode = BinauralMode::Direct;
            live.options.crossover_type = CrossoverType::Fir;
        }
        let mut host = Host::new();
        let settled = |r: &SpatialRenderer| {
            !r.speaker_stage_rebuild_pending() && !r.binaural_rebuild_pending()
        };
        host.render_until(&mut r, 400, "warm-up", &settled);
        [true, false].map(|in_room| {
            let builds = r.speaker_stage_builds();
            control.live.write().binaural.hrir_source = if in_room {
                HrirSource::Brir(sofa_fixture("rows_multispeaker_brir.sofa"))
            } else {
                HrirSource::SafKemar
            };
            host.render_until(&mut r, 1, "the bands", &|r| {
                r.speaker_stage_builds() != builds
            }) + host.render_until(&mut r, 100, "their first blocks", &settled)
        })
    };
    let without = entering(renderer_of(SpeakerLayout::preset("7.1.4").unwrap()));
    assert_eq!(without[1], 0);
    assert_eq!(entering(renderer()), without);
}

/// The first bass limit of a session, then more of them than ever before:
/// the crossover they bring, its bands and what is metered of each touch the
/// heap on no block, in any ramp mode.
#[test]
fn a_first_crossover_and_a_larger_one_stay_off_the_heap() {
    use LiveEvaluationMode::{PrecomputedCartesian, Realtime};
    let every = [
        RampMode::Off,
        RampMode::Frame,
        RampMode::Sample,
        RampMode::Interp,
    ];
    for (engine, evaluation, ramps) in [
        (CrossoverType::Lr4, PrecomputedCartesian, &every[..]),
        (CrossoverType::Lr4, Realtime, &[RampMode::Sample]),
        (
            CrossoverType::Fir,
            PrecomputedCartesian,
            &[RampMode::Sample],
        ),
    ] {
        for &ramp in ramps {
            let mut r = renderer_of(SpeakerLayout::preset("7.1.4").unwrap());
            let control = r.renderer_control();
            {
                let mut live = control.live.write();
                live.options.crossover_type = engine;
                live.options.ramp_mode = ramp;
                live.evaluation.mode = evaluation;
            }
            let mut host = Host::new();
            host.render_until(&mut r, 400, "warm-up", &|r| {
                !r.speaker_stage_rebuild_pending()
            });
            for cutoffs in [&[80.0][..], &[80.0, 200.0, 500.0], &[], &[80.0, 200.0]] {
                let heap = limit_bass(&mut r, &mut host, cutoffs);
                assert_eq!(
                    heap, 0,
                    "{engine:?}, {evaluation:?}, {ramp:?}, bass limits {cutoffs:?}"
                );
            }
        }
    }
}

#[test]
fn measurement_burst_does_not_allocate_in_the_audio_path() {
    use renderer::live_params::RendererControl;
    use renderer::measurement::{Configuration, Signal};
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    let r = renderer();
    let control: std::sync::Arc<RendererControl> = r.renderer_control();
    let now = Instant::now();
    // The signal gives itself its length and two seconds from the instant
    // it is prepared at, for a host that plays in real time; these blocks
    // render as fast as the machine goes, and more slowly than that on a
    // busy one. Prepared as of an instant that never comes, with a lease
    // as long: every frame is rendered whatever time the blocks take.
    let signal = Signal::prepare_referenced(
        omniphony_osc_contract::measurement::Sweep {
            duration_ms: 1000,
            peak_dbfs: -30.0,
            start_hz: 200.0,
            end_hz: 10000.0,
        },
        1,
        Some(0),
        Configuration {
            sample_rate: 48000,
            width: control.active_topology().speaker_layout.speakers.len(),
            speaker_generation: control.speaker_params_generation.load(Ordering::Acquire),
            geometry_generation: control.geometry_generation.load(Ordering::Acquire),
            master_gain_bits: control.live.read().master_gain.to_bits(),
        },
        now + NEVER,
    )
    .unwrap();
    control.measurement.install(signal.clone());
    control.measurement.renew(now, NEVER);
    assert_eq!(count_steady_state_of(r, false, 5600, 5500), 0);
    assert_eq!(signal.rendered_frames(), signal.total_frames());
}

/// A mono 32-bit float WAV file of `taps` in the system temporary directory.
fn filter_file(name: &str, taps: &[f32]) -> std::path::PathBuf {
    let data = taps.len() * 4;
    let mut b = Vec::new();
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&((36 + data) as u32).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&3u16.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&48_000u32.to_le_bytes());
    b.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    b.extend_from_slice(&4u16.to_le_bytes());
    b.extend_from_slice(&32u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&(data as u32).to_le_bytes());
    for t in taps {
        b.extend_from_slice(&t.to_le_bytes());
    }
    let path =
        std::env::temp_dir().join(format!("orender-alloc-{name}-{}.wav", std::process::id()));
    std::fs::write(&path, b).unwrap();
    path
}

/// Room correction filters on some outputs (one long enough to reach the
/// largest partition level, one on the head only), the others unfiltered,
/// with the correction on and off: the stage convolves every output without
/// touching the heap once its filters are resident.
#[test]
fn a_warmed_up_render_with_output_correction_does_not_allocate() {
    use renderer::output_correction::{FilterSource, OutputFilters};
    let long: Vec<f32> = (0..20_000)
        .map(|i| (-(i as f32) / 3000.0).exp() * if i % 2 == 0 { 0.5 } else { -0.4 })
        .collect();
    let long_path = filter_file("long", &long);
    let short_path = filter_file("short", &[0.7, 0.2, 0.1]);
    for enabled in [true, false] {
        let mut r = renderer();
        r.set_synchronous_stage_builds(true);
        let control = r.renderer_control();
        {
            let mut live = control.live.write();
            live.options.output_correction = enabled;
            let file = |p: &std::path::Path| Some(FilterSource::File(p.to_string_lossy().into()));
            live.output_filters =
                OutputFilters::new(vec![file(&long_path), None, file(&short_path)]);
        }
        // Past two periods of the 8192-sample level before counting.
        let allocations = count_steady_state_of(r, true, 1200, 400);
        assert_eq!(
            allocations, 0,
            "correction {enabled}: {allocations} allocation(s) in 400 warmed-up blocks"
        );
        // The filters were read: the stage ran on them.
        let status = control.output_correction_status();
        assert_eq!(
            status.generation,
            control.live.read().output_filters.generation
        );
        let taps: Vec<usize> = status
            .outputs
            .iter()
            .map(|o| o.as_ref().map_or(0, |o| o.taps))
            .collect();
        assert_eq!(&taps[..3], &[20_000, 0, 3]);
    }
    let _ = std::fs::remove_file(long_path);
    let _ = std::fs::remove_file(short_path);
}

/// The live transitions of the correction, with its worker building the
/// filter sets as a running host has it: the first filter arriving, the
/// correction switched off and on again, the filter replaced, the last one
/// removed. The worker allocates and the reclaimer frees; the render thread,
/// which only takes what the one hands over and hands back to the other what
/// it replaces, does neither.
#[test]
fn output_correction_transitions_do_not_allocate_on_the_render_thread() {
    use renderer::output_correction::{FilterSource, OutputFilters, settled_key};
    use std::sync::atomic::Ordering;
    let long: Vec<f32> = (0..20_000)
        .map(|i| (-(i as f32) / 3000.0).exp() * if i % 2 == 0 { 0.5 } else { -0.4 })
        .collect();
    let long_path = filter_file("transition-long", &long);
    let short_path = filter_file("transition-short", &[0.7, 0.2, 0.1]);
    let file = |p: &std::path::Path| Some(FilterSource::File(p.to_string_lossy().into()));
    let first = OutputFilters::new(vec![file(&long_path), None, None]);
    let replaced = first.with(0, file(&short_path)).unwrap();
    let removed = replaced.with(0, None).unwrap();

    let mut r = renderer();
    let control = r.renderer_control();
    let mut host = Host::new();
    // Past two periods of the 8192-sample level, whatever the step.
    const BLOCKS: usize = 1200;
    // Warm up without any filter: a fresh renderer allocates its first
    // blocks, which is not what this test is about.
    host.render_until(&mut r, BLOCKS, "warm-up", &|_| true);
    let base = r.output_latency_samples();
    // The worker's set for `filters`, with the correction `enabled`, has
    // landed and every output plays through it alone: the stage says so
    // itself. Neither the status (reported before the set is handed over)
    // nor the latency (the same with the correction off) tells that.
    let landed = |filters: &OutputFilters, enabled: bool| {
        let control = control.clone();
        let generation = filters.generation;
        let key = settled_key(generation, enabled);
        move |r: &SpatialRenderer| {
            control.output_correction_settled.load(Ordering::Acquire) == key
                && control.output_correction_status().generation == generation
                && r.output_latency_samples() == base + 127
        }
    };
    type Change = Box<dyn Fn(&mut LiveParams)>;
    type Done = Box<dyn Fn(&SpatialRenderer) -> bool>;
    let steps: [(&'static str, Change, Done); 5] = [
        (
            "first filter",
            Box::new({
                let f = first.clone();
                move |live| live.output_filters = f.clone()
            }),
            Box::new(landed(&first, true)),
        ),
        (
            "correction off",
            Box::new(|live| live.options.output_correction = false),
            Box::new(landed(&first, false)),
        ),
        (
            "correction on",
            Box::new(|live| live.options.output_correction = true),
            Box::new(landed(&first, true)),
        ),
        (
            "filter replaced",
            Box::new({
                let f = replaced.clone();
                move |live| live.output_filters = f.clone()
            }),
            Box::new(landed(&replaced, true)),
        ),
        (
            "last filter removed",
            Box::new({
                let f = removed.clone();
                move |live| live.output_filters = f.clone()
            }),
            Box::new(move |r: &SpatialRenderer| r.output_latency_samples() == base),
        ),
    ];
    for (name, change, done) in steps {
        change(&mut control.live.write());
        let allocations = host.render_until(&mut r, BLOCKS, name, &*done);
        assert_eq!(
            allocations, 0,
            "{name}: {allocations} allocation(s) or deallocation(s) on the render thread"
        );
    }
    let _ = std::fs::remove_file(long_path);
    let _ = std::fs::remove_file(short_path);
}

/// The worker stalled in the middle of a preparation (reading a slow disk, a
/// long filter) while the user keeps switching the correction and then leaves
/// the speaker path: the requests it cannot take yet are asked again later,
/// what the stage drops goes to the reclaimer, and the audio thread neither
/// allocates nor frees anything.
#[test]
fn output_correction_with_a_stalled_worker_keeps_off_the_heap() {
    use renderer::output_correction::{FilterSource, OutputCorrectionStage, OutputFilters};
    use std::sync::{Arc, Mutex};
    let long: Vec<f32> = (0..20_000)
        .map(|i| (-(i as f32) / 3000.0).exp() * if i % 2 == 0 { 0.5 } else { -0.4 })
        .collect();
    let path = filter_file("stalled", &long);
    let filters = OutputFilters::new(vec![Some(FilterSource::File(
        path.to_string_lossy().into(),
    ))]);
    // The worker reports each set through the sink, from inside the
    // preparation: holding the gate stalls it there.
    let gate = Arc::new(Mutex::new(()));
    let sink_gate = Arc::clone(&gate);
    let mut stage = OutputCorrectionStage::with_status_sink(
        48_000,
        Arc::new(move |_| drop(sink_gate.lock().unwrap())),
    );
    let mut buf = vec![0.1f32; 256];
    let mut step = |stage: &mut OutputCorrectionStage, enabled: bool| {
        stage.ensure(&filters, enabled, 1);
        stage.process(&mut buf, 1);
    };
    // The worker's first set, however long the worker takes over it.
    let guard = HangGuard::new("the worker's first set");
    loop {
        step(&mut stage, true);
        if stage.is_active() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        guard.check();
    }
    // Settle past the tails' periods.
    for _ in 0..200 {
        step(&mut stage, true);
    }
    let held = gate.lock().unwrap();
    let ((), allocs, frees) = count_heap_events(|| {
        for i in 0..400 {
            step(&mut stage, i % 2 == 1);
        }
        stage.deactivate();
        step(&mut stage, true);
        stage.deactivate();
    });
    drop(held);
    assert_eq!(
        (allocs, frees),
        (0, 0),
        "allocations and deallocations on the audio thread with the worker stalled"
    );
    drop(stage);
    let _ = std::fs::remove_file(path);
}

/// Set after set taken by the audio thread: a short filter, one long enough
/// to need new streams, a short one again on those streams, and in between a
/// build that panics (here in the status sink), after which the stage plays
/// on and the worker still serves the next change. The history is cleared
/// (a seek) all along. Neither the swaps, the panic nor the seeks make the
/// audio thread allocate or free.
#[test]
fn output_correction_set_swaps_and_a_panicking_build_keep_off_the_heap() {
    use renderer::output_correction::{
        FilterSamples, FilterSource, OutputCorrectionStage, OutputFilters, settled_key,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let inline = |taps: Vec<f32>| {
        let samples = FilterSamples::new(48_000, taps, 48_000).unwrap();
        OutputFilters::new(vec![Some(FilterSource::Samples(Arc::new(samples)))])
    };
    let panicking = Arc::new(AtomicBool::new(false));
    let panicked = Arc::new(AtomicU64::new(0));
    let (sink_panicking, sink_panicked) = (Arc::clone(&panicking), Arc::clone(&panicked));
    let mut stage = OutputCorrectionStage::with_status_sink(
        48_000,
        Arc::new(move |status| {
            if sink_panicking.load(Ordering::Acquire) {
                sink_panicked.store(status.generation, Ordering::Release);
                panic!("a build that panics, on purpose");
            }
        }),
    );
    let settled = Arc::new(AtomicU64::new(0));
    stage.set_settled_flag(Arc::clone(&settled));
    let mut buf = vec![0.1f32; 256];
    // Heap events until `done`, with `filters` asked for on every block.
    let mut run = |filters: &OutputFilters, what: &'static str, done: &dyn Fn() -> bool| {
        let guard = HangGuard::new(what);
        let mut heap = 0;
        while !done() {
            for block in 0..64 {
                let ((), allocs, frees) = count_heap_events(|| {
                    if block == 40 {
                        stage.clear_history();
                    }
                    stage.ensure(filters, true, 1);
                    stage.process(&mut buf, 1);
                });
                heap += allocs + frees;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
            guard.check();
        }
        heap
    };
    let mut resident = 0;
    for round in 0..4 {
        for (what, taps) in [
            ("short filter", vec![0.5, 0.25]),
            ("long filter", vec![0.01; 2_000 << round]),
            ("short filter again", vec![0.25, 0.5]),
        ] {
            let filters = inline(taps);
            resident = settled_key(filters.generation, true);
            let landed = || settled.load(Ordering::Acquire) == resident;
            assert_eq!(run(&filters, what, &landed), 0, "{what}, round {round}");
        }
        let broken = inline(vec![0.125]);
        panicking.store(true, Ordering::Release);
        let failed = || panicked.load(Ordering::Acquire) == broken.generation;
        assert_eq!(run(&broken, "panicking build", &failed), 0, "round {round}");
        panicking.store(false, Ordering::Release);
        assert_eq!(
            settled.load(Ordering::Acquire),
            resident,
            "the set before the failed one plays on"
        );
    }
    assert_ne!(resident, 0);
}

/// A measurement session holds an inline filter (a client's upload) off and
/// gives it back, at the end of the session and when its lease runs out:
/// each switch reaches the longest tail segment without the render thread
/// allocating or freeing anything.
#[test]
fn a_session_bypass_of_inline_filters_stays_off_the_heap() {
    use renderer::output_correction::{FilterSamples, FilterSource, OutputFilters, settled_key};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    let long: Vec<f32> = (0..20_000)
        .map(|i| (-(i as f32) / 3000.0).exp() * if i % 2 == 0 { 0.5 } else { -0.4 })
        .collect();
    let inline = Arc::new(FilterSamples::new(48_000, long, 48_000).unwrap());
    let filters = OutputFilters::new(vec![None, Some(FilterSource::Samples(inline)), None]);

    let mut r = renderer();
    let control = r.renderer_control();
    let mut host = Host::new();
    // Warm up without any filter, as many blocks whatever the machine: how
    // soon the worker delivers must not decide how old the renderer is when
    // the counting starts.
    host.render_until(&mut r, 200, "warm-up", &|_| true);
    let mut run = |r: &mut SpatialRenderer, what: &'static str, done: &dyn Fn() -> bool| -> u64 {
        host.render_until(r, 1, what, &|_| done())
    };
    let settled = |enabled: bool| {
        let control = control.clone();
        let key = settled_key(filters.generation, enabled);
        move || control.output_correction_settled.load(Ordering::Acquire) == key
    };
    control.live.write().output_filters = filters.clone();
    run(&mut r, "filter", &settled(true));

    // A lease that holds for as long as the worker takes over each switch:
    // one that could run out first would give the filters back before the
    // bypass was ever seen settled.
    let begin = || {
        control.measurement.renew(Instant::now(), NEVER);
        control.measurement.bypass_filters(true);
    };
    begin();
    assert_eq!(run(&mut r, "bypass on", &settled(false)), 0, "bypass on");
    control.measurement.end();
    assert_eq!(
        run(&mut r, "session ended", &settled(true)),
        0,
        "session ended"
    );
    begin();
    assert_eq!(
        run(&mut r, "bypass on again", &settled(false)),
        0,
        "bypass on again"
    );
    // Nobody ends this session: its lease, renewed one last time now that
    // the bypass has settled, runs out on the render thread. The one lease
    // here that does run out, and its length decides nothing: the blocks
    // are rendered and counted until the filters are back.
    control
        .measurement
        .renew(Instant::now(), Duration::from_millis(20));
    assert_eq!(
        run(&mut r, "lease expired", &settled(true)),
        0,
        "lease expired"
    );
    assert!(!control.measurement.filters_bypassed(Instant::now));
    assert!(
        control.measurement.filters_bypass_requested(),
        "the lease gave the filters back, not the end of the session"
    );
    control.measurement.end();
}

/// A bass-managed sequence (protocol 8): references straight to an output,
/// targets placed at their speakers through the crossover. Once its first
/// blocks have sized the source's buffers, nothing allocates.
#[test]
fn a_bass_managed_measurement_does_not_allocate_in_the_audio_path() {
    use renderer::live_params::RendererControl;
    use renderer::measurement::{Configuration, Route, Signal};
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    let r = renderer();
    let control: std::sync::Arc<RendererControl> = r.renderer_control();
    let topology = control.active_topology();
    let place = |i: usize| {
        let s = &topology.speaker_layout.speakers[i];
        Route::Source([s.x as f64, s.y as f64, s.z as f64])
    };
    let now = Instant::now();
    // Prepared as of an instant that never comes, as the burst above is.
    let signal = Signal::prepare_routes(
        omniphony_osc_contract::measurement::Sweep {
            duration_ms: 300,
            peak_dbfs: -30.0,
            start_hz: 20.0,
            end_hz: 10000.0,
        },
        1,
        &[
            Route::Direct(4),
            place(0),
            Route::Direct(4),
            place(1),
            Route::Direct(4),
        ],
        Configuration {
            sample_rate: 48000,
            width: topology.speaker_layout.speakers.len(),
            speaker_generation: control.speaker_params_generation.load(Ordering::Acquire),
            geometry_generation: control.geometry_generation.load(Ordering::Acquire),
            master_gain_bits: control.live.read().master_gain.to_bits(),
        },
        now + NEVER,
    )
    .unwrap();
    control.measurement.install(signal.clone());
    control.measurement.renew(now, NEVER);
    let total = signal.total_frames() as usize;
    assert_eq!(
        count_steady_state_of(r, false, total / BLOCK + 100, total / BLOCK),
        0
    );
    assert_eq!(signal.rendered_frames(), signal.total_frames());
}

/// A seek, and the speakers taken up again after direct headphones, empty
/// the crossover and the delays in place.
#[test]
fn emptying_the_speaker_stage_does_not_touch_the_heap() {
    for engine in [CrossoverType::Lr4, CrossoverType::Fir] {
        let mut r = renderer();
        let control = r.renderer_control();
        {
            let mut live = control.live.write();
            live.options.crossover_type = engine;
            for speaker in 0..12 {
                live.speakers.entry(speaker).or_default().delay_ms = 5.0;
            }
        }
        control
            .speaker_params_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        // Unmetered: the lists of a metered block differ from path to path.
        let mut host = Host::new();
        host.meters_every = usize::MAX;
        host.block = 1;
        let settled = |r: &SpatialRenderer| {
            !r.speaker_stage_rebuild_pending() && !r.binaural_rebuild_pending()
        };
        host.render_until(&mut r, 400, "warm-up", &settled);
        // Both start the channels over, which costs each object the buffer of
        // its last gains. The seek empties the stage on top.
        r.begin_segment();
        let segment = host.render_until(&mut r, 100, "the segment", &|_| true);
        r.reset_runtime_state();
        let seek = host.render_until(&mut r, 100, "the seek", &|_| true);
        assert_eq!(seek, segment, "{engine:?}: the seek");
        for round in 0..3 {
            control.live.write().binaural.output_mode = OutputMode::Binaural;
            host.render_until(&mut r, 100, "the headphones", &settled);
            assert_eq!(r.output_channel_count(), 2);
            control.live.write().binaural.output_mode = OutputMode::SpeakerArray;
            let heap = host.render_until(&mut r, 200, "the speakers", &settled);
            assert_eq!(r.output_channel_count(), 12);
            assert_eq!(heap, 0, "{engine:?}, round {round}: the speakers");
        }
    }
}
