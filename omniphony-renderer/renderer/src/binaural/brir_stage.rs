//! The BRIR render stage of the cascaded binaural path.
//!
//! The cascade (the `cascade` module of [`crate::spatial_renderer`]) mixes
//! the programme onto the app's speaker layout as a virtual room; with a
//! room impulse response set selected ([`super::HrirSource::Brir`]) this
//! stage takes over from the HRTF binaural stage and convolves each virtual
//! speaker bus with the pair measured from the nearest emitter of the set,
//! at the head orientation nearest the tracked one. Nothing else is
//! applied: the propagation delay, the interaural delay, the reflections
//! and the tail are the measurement. A non-spatialized bus is fed as on the
//! HRTF path ([`super::ChannelFeed`]): the LFE low-passed and leveled
//! ([`super::lfe`]), then through the room's LFE loudspeakers where it
//! measures them or to both ears; any other bus dry to both ears at
//! constant power. Every bus but the LFE's waits on its way in for the LFE's
//! low-pass.
//!
//! # Streaming
//!
//! The responses are partitioned non-uniformly
//! ([`crate::partitioned_conv::nonuniform`]): their head on blocks of
//! [`BRIR_BLOCK`] samples, their tail on the larger blocks of
//! [`BRIR_LADDER`]. One [`InputHistory`] per bus carries the head. When the
//! buses complete a block, every bus is analysed once, and for each ear the
//! kernels of every bus are accumulated in the frequency domain before a
//! single inverse transform — one IFFT per ear per block however many
//! buses. The tail segments work the same way on their own blocks, each
//! spreading the work of one of its blocks over the head blocks of that
//! period, and add their share of the output to every head block. The
//! host's frames are decoupled from the block: samples are pushed one at a
//! time and the output is read from a block-sized FIFO, so the convolution
//! adds exactly `BRIR_BLOCK − 1` samples of latency to the wait for the
//! LFE's low-pass, both reported through [`BrirStage::latency_samples`].
//!
//! # Kernels and the worker
//!
//! The set stays in the time domain; only the *active orientation* is
//! partitioned, as a `KernelBank` (one pair per emitter). Banks and sets
//! are built off the audio thread ([`crate::stage_worker`]): the stage
//! compares, sends a request, and keeps convolving the current bank until
//! the new one lands. A bank swap is blended over
//! one block ([`crate::partitioned_conv::ConvolutionPlan::finish_blend`])
//! by the head, on the block it lands on. A tail segment's blocks are
//! computed a period ahead, so each segment takes the new bank at the first
//! of its periods to start from there on, and ramps to it over the first
//! [`BRIR_BLOCK`] samples of that period's output ([`TailStreams::run`]): a
//! part of the response follows the head no later than it lies into the
//! response. Banks and sets the stage replaces are freed on a thread of
//! their own. The set loaded for a head-tracked listener holds every orientation; without tracking only the one nearest straight ahead
//! is resident (see [`crate::live_params::BrirLiveParams`]).

use std::sync::{Arc, Weak};

use super::brir::{BrirLoadOptions, BrirSet};
use super::head_pose::HeadPose;
use super::lfe::{self, LfeFilter, LfeGain};
use super::{ChannelFeed, DIRECT_EAR_GAIN};
use crate::delay_line::IntegerDelay;
use crate::partitioned_conv::nonuniform::{
    NonUniformKernel, NonUniformPlan, TailBanks, TailStreams,
};
use crate::partitioned_conv::{InputHistory, OutputScratch};
use crate::stage_worker::{StageBuilder, StageWorker, StatusSink};

/// Partition size of the head of the BRIR convolution, in samples. Sets the
/// convolution's own latency (`BRIR_BLOCK − 1`) and the grain the work is
/// done in: the stage computes once per `BRIR_BLOCK` samples.
pub const BRIR_BLOCK: usize = 128;

/// Block sizes the responses are partitioned on: the head, then the tail
/// segments. A segment of block `B` starts `2·B − BRIR_BLOCK` taps into the
/// response and is used once the responses reach far enough past that
/// (see [`NonUniformPlan::levels_for`]).
///
/// A ratio of four between sizes is where the two costs balance. Per head
/// block a level's transforms cost about as much as three or four
/// partitions, and this ratio leaves seven partitions on the head and six
/// on each inner segment; a ratio of two takes two levels where this takes
/// one to save two partitions, a ratio of eight saves one level in three
/// for ten partitions more. The last size bounds the largest single
/// transform, the one piece of a period's work that cannot be split across
/// head blocks; past it a longer response only adds partitions of that
/// size.
pub const BRIR_LADDER: [usize; 4] = [BRIR_BLOCK, 512, 2048, 8192];

/// Angle between a virtual speaker and the emitter it is rendered from
/// above which the mapping is logged as a mismatch, degrees.
const MISMATCH_WARN_DEG: f32 = 10.0;

/// Buses the mapping is sized for at construction, so that a set landing on
/// up to this many does not allocate on the audio thread.
const PREALLOC_BUSES: usize = 64;

/// What the last BRIR load produced, for the control surface.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BrirStatus {
    /// The file asked for (empty when no BRIR source is selected).
    pub path: String,
    /// The resident set, when the load succeeded.
    pub loaded: Option<BrirSummary>,
    /// Why the file is not in use (the cascade then runs on the HRTF stage).
    pub error: Option<String>,
}

/// Shape of a resident BRIR set.
#[derive(Debug, Clone, PartialEq)]
pub struct BrirSummary {
    pub conventions: String,
    pub emitters: usize,
    /// Each emitter's position relative to the listener, in the renderer's
    /// frame (`x` right, `y` front, `z` up, metres), in the set's order: the
    /// virtual loudspeakers a BRIR source renders onto
    /// ([`crate::speaker_layout::SpeakerLayout::from_brir_emitters`]), but
    /// for a room's LFE loudspeakers ([`crate::binaural::brir::lfe_emitters`]),
    /// which carry the LFE instead.
    pub emitter_positions: Vec<[f32; 3]>,
    pub orientations: usize,
    pub max_taps: usize,
    pub sample_rate: u32,
    pub bytes: usize,
    /// The file's `RoomType`, when it states one.
    pub room_type: Option<String>,
    /// The room's two opposite corners, relative to the listener in the
    /// renderer's frame, metres, when the file states them.
    pub room_corners_m: Option<[[f32; 3]; 2]>,
}

impl BrirSummary {
    fn of(set: &BrirSet) -> Self {
        Self {
            conventions: set.conventions().to_string(),
            emitters: set.emitters().len(),
            emitter_positions: set.emitters().to_vec(),
            orientations: set.orientations().len(),
            max_taps: set.max_taps(),
            sample_rate: set.sample_rate(),
            bytes: set.bytes(),
            room_type: set.room_type().map(str::to_owned),
            room_corners_m: set.room_corners(),
        }
    }
}

/// Where the stage reports each load's [`BrirStatus`].
pub type BrirStatusSink = StatusSink<BrirStatus>;

/// What a load is identified by: the file, the load options, and the
/// generation of the room-response file
/// ([`RendererControl::brir_file_generation`], moved when the file was
/// replaced under its name). A change reloads.
///
/// [`RendererControl::brir_file_generation`]: crate::live_params::RendererControl::brir_file_generation
#[derive(Debug, Clone, PartialEq)]
struct LoadKey {
    path: Arc<str>,
    opts: BrirLoadOptions,
    file_generation: u64,
}

/// The partitioned pairs of every emitter at one head orientation.
pub(crate) struct KernelBank {
    /// The set the bank was built from: see [`Self::is_of`].
    set: Weak<BrirSet>,
    orientation: usize,
    /// `[emitter] → [left, right]`, every kernel cut into the levels the
    /// set's longest response calls for; then, for a room that measures its
    /// LFE loudspeakers, the LFE's ([`BrirSet::lfe_pair`]).
    kernels: Vec<[NonUniformKernel; 2]>,
}

impl KernelBank {
    /// Whether the bank was built from `set`. That set may be gone by now:
    /// the bank's reference keeps its address from going to another.
    fn is_of(&self, set: &Arc<BrirSet>) -> bool {
        std::ptr::eq(self.set.as_ptr(), Arc::as_ptr(set))
    }
}

fn build_bank(plan: &NonUniformPlan, set: &Arc<BrirSet>, orientation: usize) -> KernelBank {
    let levels = plan.levels_for(set.max_taps());
    let partition = |pair: &super::brir::BrirPair| {
        [
            plan.partition(&pair.left, levels),
            plan.partition(&pair.right, levels),
        ]
    };
    let kernels = (0..set.emitters().len())
        .map(|e| partition(set.pair(e, orientation)))
        .chain(set.lfe_pair(orientation).as_ref().map(partition))
        .collect();
    KernelBank {
        set: Arc::downgrade(set),
        orientation,
        kernels,
    }
}

/// The streaming state of every bus, sized for one set's longest kernel.
struct Streams {
    /// Longest kernel the state is sized for, in samples.
    taps: usize,
    /// One head history per bus.
    inputs: Vec<InputHistory>,
    /// Per bus, holds it back until the LFE is through its low-pass (see
    /// [`lfe::delay_samples`]). The LFE's own line runs on silence, unread,
    /// so a bus whose feed changes finds nothing stale in it.
    lfe_waits: Vec<IntegerDelay>,
    tails: TailStreams,
    /// One entry per tail segment.
    tail_banks: Vec<TailBanks<KernelBank>>,
}

impl Streams {
    /// What an unready stage holds.
    fn empty() -> Self {
        Self {
            taps: 0,
            inputs: Vec::new(),
            lfe_waits: Vec::new(),
            tails: TailStreams::empty(),
            tail_banks: Vec::new(),
        }
    }

    /// Silent state for `buses` buses convolved with `bank`, a bank of a
    /// set whose longest kernel is `taps` samples, each held back `lfe_wait`
    /// samples (allocating).
    fn new(
        plan: &NonUniformPlan,
        taps: usize,
        bank: &Arc<KernelBank>,
        buses: usize,
        lfe_wait: usize,
    ) -> Self {
        let levels = plan.levels_for(taps);
        let capacity = plan.partitions_for(0, levels, taps);
        Self {
            taps,
            inputs: (0..buses)
                .map(|_| plan.head().make_input(capacity))
                .collect(),
            lfe_waits: (0..buses).map(|_| IntegerDelay::new(lfe_wait)).collect(),
            tails: plan.make_tails(levels, taps, buses, 2),
            tail_banks: TailBanks::for_levels(levels, bank),
        }
    }
}

/// A loaded set with everything the audio thread needs to start on it.
struct Loaded {
    set: Arc<BrirSet>,
    bank: Arc<KernelBank>,
    streams: Streams,
}

/// How the load of `key` ended.
struct LoadOutcome {
    key: LoadKey,
    /// `None` when the file cannot be used: the stage then has no set.
    loaded: Option<Loaded>,
}

/// What the stage asks its worker for.
enum Request {
    Load {
        key: LoadKey,
        buses: usize,
    },
    Bank {
        set: Arc<BrirSet>,
        orientation: usize,
    },
}

/// What has been built and not adopted yet: how the last load ended and the
/// last orientation bank, each on its own. The set is adopted at the start of a
/// frame and the bank on a block, so either may still wait when the other is
/// taken.
#[derive(Default)]
struct Built {
    load: Option<LoadOutcome>,
    bank: Option<Arc<KernelBank>>,
}

impl Built {
    /// Replace what `newer` brings, and leave in it what it replaced.
    fn update(&mut self, newer: &mut Self) {
        if newer.load.is_some() {
            std::mem::swap(&mut self.load, &mut newer.load);
        }
        if newer.bank.is_some() {
            std::mem::swap(&mut self.bank, &mut newer.bank);
        }
    }
}

/// What the audio thread hands back to be freed on the reclaimer's thread.
/// The fields are never read: they are carried only to be dropped.
///
/// What the stage retires from one look at the queue's room to the next, the
/// swaps under way included, stays within
/// [`crate::stage_worker::RETIRE_RESERVE`]:
///
/// - a frame's [`BrirStage::ensure_loaded`]: seven at most, the key a change
///   replaces, an outcome's box and key, and, for a set it adopts or a
///   failure that leaves it none, the previous set, bank and streams and the
///   bank of an interrupted fade;
/// - a block: the box, a bank for a set no longer resident or the one a
///   swap fades out, and two banks per tail level (three levels) until the
///   last swap has reached them all. New streams start with none of these;
/// - a relayout: the streams. It does not look at the room first, as the
///   stage is silent until its streams fit the buses.
#[allow(dead_code)]
enum Retired {
    Built(Box<Built>),
    Key(LoadKey),
    Set(Arc<BrirSet>),
    Bank(Arc<KernelBank>),
    Streams(Streams),
}

/// Loads sets and partitions orientation banks for a stage.
struct Builder {
    plan: NonUniformPlan,
    sample_rate: u32,
}

impl StageBuilder for Builder {
    const WORKER_NAME: &'static str = "binaural-brir-worker";
    const RECLAIMER_NAME: &'static str = "binaural-brir-reclaim";
    type Request = Request;
    type Status = BrirStatus;
    type Output = Built;
    type Retired = Retired;

    fn build(
        &self,
        request: Request,
        stores: &crate::managed_files::StoreRoot,
        sink: &BrirStatusSink,
    ) -> Option<Built> {
        match request {
            Request::Load { key, buses } => {
                let loaded =
                    BrirStage::load_ready(&self.plan, &key, buses, self.sample_rate, sink, stores);
                Some(Built {
                    load: Some(LoadOutcome { key, loaded }),
                    bank: None,
                })
            }
            Request::Bank { set, orientation } => Some(Built {
                load: None,
                bank: Some(Arc::new(build_bank(&self.plan, &set, orientation))),
            }),
        }
    }

    /// A load supersedes everything before it, and a bank asked for after
    /// it: that one is for the set the load replaces.
    fn coalesce(older: Request, newer: Request) -> Request {
        match (&older, &newer) {
            (Request::Load { .. }, Request::Bank { .. }) => older,
            _ => newer,
        }
    }

    /// A bank built right after a load must not replace a set nobody has
    /// taken yet, nor the other way round.
    fn merge(mut waiting: Built, mut newer: Built) -> Built {
        waiting.update(&mut newer);
        waiting
    }
}

/// See the module doc.
pub struct BrirStage {
    sample_rate: u32,
    plan: NonUniformPlan,
    /// The load last wanted.
    key: Option<LoadKey>,
    /// Its request has not reached the worker yet: the queue was full. Sent
    /// again on the next frame.
    load_due: bool,
    set: Option<Arc<BrirSet>>,
    bank: Option<Arc<KernelBank>>,
    /// The bank on its way out during the block a swap lands in.
    fade_from: Option<Arc<KernelBank>>,
    /// Orientation requested from the worker and not delivered yet.
    pending_orientation: Option<usize>,
    worker: StageWorker<Builder>,
    /// What was taken from the worker and not adopted yet. The box is only
    /// ever swapped, so that taking an outcome does not free one.
    landed: Box<Built>,
    /// Per bus: the kernel it is rendered from - an emitter's, or the
    /// room's LFE past them - `None` for a bus fed to both ears.
    bus_emitter: Vec<Option<usize>>,
    /// Per bus: how it is fed. The LFE is low-passed and leveled on its way
    /// in (see [`super::lfe`]), whether it then goes through the room's LFE
    /// loudspeakers or straight to both ears; another direct bus goes to
    /// both ears dry.
    bus_feed: Vec<ChannelFeed>,
    /// Per bus: the LFE's low-pass (unused on the others).
    lfe_lp: Vec<LfeFilter>,
    /// What that low-pass delays the LFE by, in samples, and the other buses
    /// with it ([`lfe::delay_samples`]).
    lfe_wait: usize,
    /// The LFE's level over the mains (see [`super::lfe`]).
    lfe_gain: LfeGain,
    /// Identity of the bus geometry `bus_emitter` was built for.
    geometry_id: usize,
    /// The [`Self::set_generation`] `bus_emitter` was built against.
    mapped_generation: u64,
    streams: Streams,
    scratch: [OutputScratch; 2],
    ear_block: [Vec<f32>; 2],
    /// Interleaved stereo output of the last completed block.
    fifo: Vec<f32>,
    read_pos: usize,
    /// Bumped on every set swap.
    set_generation: u64,
    /// See [`Self::install_set`].
    #[cfg(test)]
    pinned: bool,
}

impl BrirStage {
    /// A stage whose load status goes nowhere.
    pub fn new(sample_rate: u32) -> Self {
        Self::with_status_sink(sample_rate, Arc::new(|_| {}))
    }

    /// A stage reporting every load's [`BrirStatus`] to `sink`.
    pub fn with_status_sink(sample_rate: u32, sink: BrirStatusSink) -> Self {
        Self::with_ladder(sample_rate, sink, &BRIR_LADDER)
    }

    /// A stage partitioning its responses on `ladder`, whose first size is
    /// [`BRIR_BLOCK`]. The output does not depend on the ladder beyond
    /// rounding (and the moment a tail segment follows a bank swap); the
    /// cost does.
    fn with_ladder(sample_rate: u32, sink: BrirStatusSink, ladder: &[usize]) -> Self {
        Self::on_worker(sample_rate, ladder, |builder| {
            StageWorker::with_status_sink(builder, sink)
        })
    }

    /// The stage on the worker `start` makes of its builder.
    fn on_worker(
        sample_rate: u32,
        ladder: &[usize],
        start: impl FnOnce(Builder) -> StageWorker<Builder>,
    ) -> Self {
        debug_assert_eq!(ladder[0], BRIR_BLOCK);
        let plan = NonUniformPlan::new(ladder);
        let worker = start(Builder {
            plan: plan.clone(),
            sample_rate,
        });
        Self {
            sample_rate,
            scratch: [plan.head().make_scratch(), plan.head().make_scratch()],
            plan,
            key: None,
            load_due: false,
            set: None,
            bank: None,
            fade_from: None,
            pending_orientation: None,
            worker,
            landed: Box::default(),
            bus_emitter: Vec::with_capacity(PREALLOC_BUSES),
            bus_feed: Vec::with_capacity(PREALLOC_BUSES),
            lfe_lp: Vec::with_capacity(PREALLOC_BUSES),
            lfe_wait: lfe::delay_samples(sample_rate),
            lfe_gain: LfeGain::default(),
            geometry_id: usize::MAX,
            mapped_generation: 0,
            streams: Streams::empty(),
            ear_block: [vec![0.0; BRIR_BLOCK], vec![0.0; BRIR_BLOCK]],
            fifo: vec![0.0; 2 * BRIR_BLOCK],
            read_pos: 0,
            set_generation: 0,
            #[cfg(test)]
            pinned: false,
        }
    }

    /// Load sets and build orientation banks on the calling thread, inside
    /// [`Self::ensure_loaded`] and the block that asks for a new
    /// orientation, so each lands on the very frame that requests it.
    ///
    /// For offline renders: the asynchronous swap lands at whichever block
    /// the worker happens to finish by, so two renders of the same input
    /// would differ. A live host must leave this off — a load reads a SOFA
    /// file and partitions every kernel, which the audio thread must never
    /// wait for. The steady-state per-frame cost is the same either way. Set
    /// it before the first frame: a load already handed to the worker still
    /// lands late.
    pub fn set_synchronous_builds(&mut self, on: bool) {
        self.worker.set_synchronous_builds(on);
    }

    /// Load `key` with everything the audio thread needs to start on it (the
    /// front bank, the streams of `buses` buses), reporting the outcome to
    /// `sink`. `None` when the file cannot be used.
    fn load_ready(
        plan: &NonUniformPlan,
        key: &LoadKey,
        buses: usize,
        sample_rate: u32,
        sink: &BrirStatusSink,
        stores: &crate::managed_files::StoreRoot,
    ) -> Option<Loaded> {
        match Self::load(key, sample_rate, stores) {
            Ok(set) => {
                let set = Arc::new(set);
                let (yaw, pitch) = (0.0, 0.0);
                let front = set.nearest_orientation(yaw, pitch);
                let bank = Arc::new(build_bank(plan, &set, front));
                let wait = lfe::delay_samples(sample_rate);
                let streams = Streams::new(plan, set.max_taps(), &bank, buses, wait);
                sink(BrirStatus {
                    path: key.path.to_string(),
                    loaded: Some(BrirSummary::of(&set)),
                    error: None,
                });
                Some(Loaded { set, bank, streams })
            }
            Err(e) => {
                log::warn!(
                    "binaural: BRIR '{}' unavailable ({e}); the cascade runs on the HRTF stage",
                    key.path
                );
                sink(BrirStatus {
                    path: key.path.to_string(),
                    loaded: None,
                    error: Some(e),
                });
                None
            }
        }
    }

    #[cfg(feature = "sofa")]
    fn load(
        key: &LoadKey,
        sample_rate: u32,
        stores: &crate::managed_files::StoreRoot,
    ) -> Result<BrirSet, String> {
        if key.path.trim().is_empty() {
            return Err("no BRIR file selected".to_string());
        }
        BrirSet::from_sofa(&key.path, stores, sample_rate, &key.opts).map_err(|e| e.to_string())
    }

    #[cfg(not(feature = "sofa"))]
    fn load(
        _key: &LoadKey,
        _sample_rate: u32,
        _stores: &crate::managed_files::StoreRoot,
    ) -> Result<BrirSet, String> {
        Err("SOFA support not built into this renderer (enable the 'sofa' feature)".to_string())
    }

    /// Look bare names up in `stores`: the engine's own HRTF store.
    pub fn set_stores(&mut self, stores: crate::managed_files::StoreRoot) {
        self.worker.set_stores(stores);
    }

    /// Engine rate the stage was built for.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Samples the stage delays the buses by: the wait for the LFE's
    /// low-pass (see [`super::lfe`]), then the convolution's `BRIR_BLOCK − 1`.
    pub fn latency_samples(&self) -> usize {
        self.lfe_wait + self.plan.head().latency_samples()
    }

    /// Whether a set and its bank are resident: the stage can render.
    pub fn is_ready(&self) -> bool {
        self.set.is_some() && self.bank.is_some()
    }

    /// Bumped on every set swap (observable by tests and diagnostics).
    pub fn set_generation(&self) -> u64 {
        self.set_generation
    }

    /// The resident set, if any.
    pub fn set(&self) -> Option<&Arc<BrirSet>> {
        self.set.as_ref()
    }

    /// Orientation index of the bank being convolved.
    pub fn bank_orientation(&self) -> Option<usize> {
        self.bank.as_ref().map(|b| b.orientation)
    }

    /// Whether the stage may take an outcome up: what that retires fits in
    /// the reclaimer's queue. An offline render does not wait for it, its
    /// output must not depend on how fast that thread is.
    fn may_take(&self) -> bool {
        self.worker.has_room() || self.worker.builds_synchronously()
    }

    /// Bring what the worker has finished over to `landed`.
    fn collect(&mut self) {
        if let Some(mut built) = self.worker.take() {
            self.landed.update(&mut built);
            self.worker.retire(Retired::Built(built));
        }
    }

    /// Track the requested file and options; called once per frame from the
    /// audio thread. Steady state is one compare. A change sends a load
    /// request to the worker; the stage keeps its current set until the new
    /// one lands, then swaps (and the streams of `buses` buses come pre-built
    /// with it). A file that cannot be used leaves it without a set: the one
    /// before it is no longer the room asked for, and the status says that
    /// none is loaded.
    ///
    /// With [`Self::set_synchronous_builds`] on, the load runs here instead
    /// and the new set is live on this frame.
    ///
    /// Nothing here allocates or frees otherwise: what is replaced goes to
    /// the reclaimer, and while that thread is behind the stage keeps the
    /// set it has rather than run out of room for what a change replaces.
    pub fn ensure_loaded(
        &mut self,
        path: &Arc<str>,
        opts: &BrirLoadOptions,
        file_generation: u64,
        buses: usize,
    ) {
        #[cfg(test)]
        if self.pinned {
            return;
        }
        if !self.may_take() {
            return;
        }
        let changed = match &self.key {
            Some(k) => k.path != *path || k.opts != *opts || k.file_generation != file_generation,
            None => true,
        };
        if changed {
            let key = LoadKey {
                path: Arc::clone(path),
                opts: *opts,
                file_generation,
            };
            // Its file name may have no other holder left.
            if let Some(old) = self.key.replace(key) {
                self.worker.retire(Retired::Key(old));
            }
            self.load_due = true;
        }
        if self.load_due
            && let Some(key) = &self.key
        {
            self.load_due = !self.worker.request(|| Request::Load {
                key: key.clone(),
                buses,
            });
        }
        self.collect();
        let Some(LoadOutcome { key, loaded }) = self.landed.load.take() else {
            return;
        };
        let wanted = self.key.as_ref() == Some(&key);
        // Equal to the stage's own, but not always the same string.
        self.worker.retire(Retired::Key(key));
        match loaded {
            Some(loaded) if wanted => self.adopt(loaded),
            Some(loaded) => self.discard(loaded),
            None if wanted => self.unload(),
            // The failure of a load no longer wanted: the one that is may
            // still land, and the set plays until then.
            None => {}
        }
    }

    /// Give up the resident set, if any: the stage is unready until the next
    /// one lands.
    fn unload(&mut self) {
        let Some(set) = self.set.take() else {
            return;
        };
        self.worker.retire(Retired::Set(set));
        if let Some(old) = self.bank.take() {
            self.worker.retire(Retired::Bank(old));
        }
        if let Some(old) = self.fade_from.take() {
            self.worker.retire(Retired::Bank(old));
        }
        let old = std::mem::replace(&mut self.streams, Streams::empty());
        if !old.inputs.is_empty() {
            self.worker.retire(Retired::Streams(old));
        }
        self.pending_orientation = None;
    }

    /// Retire a set that is no longer wanted.
    fn discard(&mut self, loaded: Loaded) {
        self.worker.retire(Retired::Set(loaded.set));
        self.worker.retire(Retired::Bank(loaded.bank));
        self.worker.retire(Retired::Streams(loaded.streams));
    }

    /// Swap a freshly loaded set in, retiring the previous one.
    fn adopt(&mut self, loaded: Loaded) {
        if let Some(old) = self.set.replace(loaded.set) {
            self.worker.retire(Retired::Set(old));
        }
        if let Some(old) = self.bank.replace(loaded.bank) {
            self.worker.retire(Retired::Bank(old));
        }
        if let Some(old) = self.fade_from.take() {
            self.worker.retire(Retired::Bank(old));
        }
        let old_streams = std::mem::replace(&mut self.streams, loaded.streams);
        if !old_streams.inputs.is_empty() {
            self.worker.retire(Retired::Streams(old_streams));
        }
        // The load's streams start from silence: so do the low-passes.
        for lp in &mut self.lfe_lp {
            lp.reset();
        }
        self.pending_orientation = None;
        self.fifo.fill(0.0);
        self.read_pos = 0;
        self.set_generation += 1;
    }

    /// Install a set (tests), which plays whatever file is asked for from
    /// then on: [`Self::ensure_loaded`] loads nothing.
    #[cfg(test)]
    pub(crate) fn install_set(&mut self, set: Arc<BrirSet>, buses: usize) {
        self.swap_set_in(set, buses);
        self.pinned = true;
    }

    /// Swap a set in directly (tests): the front bank is built on the
    /// calling thread and the stage is ready on return.
    #[cfg(test)]
    fn swap_set_in(&mut self, set: Arc<BrirSet>, buses: usize) {
        let front = set.nearest_orientation(0.0, 0.0);
        let bank = Arc::new(build_bank(&self.plan, &set, front));
        let streams = Streams::new(&self.plan, set.max_taps(), &bank, buses, self.lfe_wait);
        self.adopt(Loaded { set, bank, streams });
    }

    /// Install a set as the load of `path` with `opts` would (tests): the
    /// stage tracks that file, so [`Self::ensure_loaded`] asks for nothing
    /// more, and the load's status is reported to the sink.
    #[cfg(test)]
    pub(crate) fn install_set_as(
        &mut self,
        path: &str,
        opts: BrirLoadOptions,
        set: Arc<BrirSet>,
        buses: usize,
    ) {
        let key = LoadKey {
            path: path.into(),
            opts,
            file_generation: 0,
        };
        let front = set.nearest_orientation(0.0, 0.0);
        let bank = Arc::new(build_bank(&self.plan, &set, front));
        let streams = Streams::new(&self.plan, set.max_taps(), &bank, buses, self.lfe_wait);
        self.worker.report(BrirStatus {
            path: key.path.to_string(),
            loaded: Some(BrirSummary::of(&set)),
            error: None,
        });
        self.key = Some(key);
        self.adopt(Loaded { set, bank, streams });
    }

    /// Map the virtual speakers onto the set's emitters and size the
    /// streams. `geometry_id` identifies the bus geometry: two geometries
    /// never share one, however long ago the first was mapped, so it is no
    /// address. Steady state is two compares. A bus is rendered from the
    /// emitter nearest to it in direction, never from an LFE loudspeaker;
    /// mismatches beyond `MISMATCH_WARN_DEG` (10°) and emitters shared by
    /// several buses are logged once per mapping. The LFE's bus is rendered
    /// from the room's LFE loudspeakers where it measures them, and fed to
    /// both ears otherwise; any other direct bus (a "fixed bed" speaker) is
    /// fed to both ears, never through the LFE loudspeakers.
    pub fn configure_buses(
        &mut self,
        positions: &[[f64; 3]],
        feed: &[ChannelFeed],
        geometry_id: usize,
    ) {
        let Some(set) = self.set.as_ref() else {
            return;
        };
        let total = positions.len();
        if self.geometry_id != geometry_id
            || self.mapped_generation != self.set_generation
            || self.bus_emitter.len() != total
        {
            self.bus_emitter.clear();
            // The low-passes carry on through a remap, like the buses'
            // convolution histories: a topology republish must not restart
            // a playing LFE from rest (a thump). A bus new to the map starts
            // at rest, and one whose feed changes starts over.
            self.lfe_lp.resize(total, LfeFilter::new(self.sample_rate));
            for (b, lp) in self.lfe_lp.iter_mut().enumerate() {
                let now = feed.get(b).copied().unwrap_or_default();
                if self.bus_feed.get(b).copied() != Some(now) {
                    lp.reset();
                }
            }
            self.bus_feed.clear();
            self.bus_feed
                .extend((0..total).map(|b| feed.get(b).copied().unwrap_or_default()));
            let emitters = set.emitters();
            let unit = |p: [f32; 3]| {
                let n = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
                if n > 1e-9 {
                    [p[0] / n, p[1] / n, p[2] / n]
                } else {
                    [0.0, 1.0, 0.0]
                }
            };
            // The LFE's kernel follows the emitters' in every bank.
            let lfe_kernel = (0..emitters.len())
                .any(|e| set.is_lfe(e))
                .then_some(emitters.len());
            for (b, p) in positions.iter().enumerate() {
                match feed.get(b).copied().unwrap_or_default() {
                    ChannelFeed::Lfe => {
                        self.bus_emitter.push(lfe_kernel);
                        continue;
                    }
                    ChannelFeed::Dry => {
                        self.bus_emitter.push(None);
                        continue;
                    }
                    ChannelFeed::Spatialized => {}
                }
                let d = unit([p[0] as f32, p[1] as f32, p[2] as f32]);
                let Some((best, dot)) = emitters
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| !set.is_lfe(i))
                    .map(|(i, &e)| (i, unit(e)))
                    .map(|(i, e)| (i, d[0] * e[0] + d[1] * e[1] + d[2] * e[2]))
                    .fold(None, |acc: Option<(usize, f32)>, x| match acc {
                        Some(a) if a.1 >= x.1 => Some(a),
                        _ => Some(x),
                    })
                else {
                    self.bus_emitter.push(None);
                    continue;
                };
                let angle = dot.clamp(-1.0, 1.0).acos().to_degrees();
                if angle > MISMATCH_WARN_DEG {
                    log::warn!(
                        "BRIR: virtual speaker {b} is {angle:.0}° from its nearest emitter {best}; the set has no loudspeaker there"
                    );
                }
                self.bus_emitter.push(Some(best));
            }
            let mut used = 0;
            for e in 0..emitters.len() {
                let n = self.bus_emitter.iter().filter(|&&b| b == Some(e)).count();
                used += usize::from(n > 0);
                if n > 1 {
                    log::warn!("BRIR: emitter {e} serves {n} virtual speakers");
                }
            }
            let direct_buses = self.bus_feed.iter().filter(|f| f.is_direct()).count();
            let lfe_buses = self
                .bus_feed
                .iter()
                .filter(|&&f| f == ChannelFeed::Lfe)
                .count();
            log::info!(
                "BRIR: {} virtual speakers → {} emitters used of {} ({} direct{})",
                total,
                used,
                emitters.len(),
                direct_buses,
                if lfe_kernel.is_some() && lfe_buses > 0 {
                    ", through the room's LFE loudspeakers"
                } else {
                    ""
                }
            );
            self.geometry_id = geometry_id;
            self.mapped_generation = self.set_generation;
        }
        // Streams: pre-built by the load for the bus count then; a relayout
        // since is the rare case that allocates here.
        if self.streams.inputs.len() != total || self.streams.taps != set.max_taps() {
            let Some(bank) = self.bank.as_ref() else {
                return;
            };
            let streams = Streams::new(&self.plan, set.max_taps(), bank, total, self.lfe_wait);
            let old = std::mem::replace(&mut self.streams, streams);
            if !old.inputs.is_empty() {
                self.worker.retire(Retired::Streams(old));
            }
            // Fresh streams, fresh low-passes.
            for lp in &mut self.lfe_lp {
                lp.reset();
            }
            self.fifo.fill(0.0);
            self.read_pos = 0;
        }
    }

    /// Silence the stage in place, as a fresh load's streams start: every
    /// bus history, every tail segment and the output block. The set, its
    /// bank and the bus mapping stay. What a seek needs: the room's tail of
    /// what played before must not ring on into what plays next. Nothing
    /// allocates.
    pub fn clear_history(&mut self) {
        for input in &mut self.streams.inputs {
            input.reset();
        }
        for wait in &mut self.streams.lfe_waits {
            wait.clear();
        }
        self.streams.tails.reset();
        if let Some(bank) = self.bank.as_ref() {
            for banks in &mut self.streams.tail_banks {
                banks.restart_on(bank, |old| self.worker.retire(Retired::Bank(old)));
            }
        }
        if let Some(old) = self.fade_from.take() {
            self.worker.retire(Retired::Bank(old));
        }
        for scratch in &mut self.scratch {
            scratch.clear();
        }
        for lp in &mut self.lfe_lp {
            lp.reset();
        }
        self.fifo.fill(0.0);
        self.read_pos = 0;
    }

    /// The LFE's level over the mains, in dB: the live option
    /// `binaural_lfe_gain_db` (see [`super::lfe`]). Cheap to call every
    /// frame.
    pub fn set_lfe_gain_db(&mut self, db: f32) {
        self.lfe_gain.set_db(db);
    }

    /// Per bus: the kernel it is rendered from - emitter `n`, or the room's
    /// LFE at `emitters().len()` - or `None` when it is fed to both ears.
    pub fn bus_emitters(&self) -> &[Option<usize>] {
        &self.bus_emitter
    }

    /// Convolve one frame of interleaved buses (`total` per sample) into
    /// `out` (interleaved stereo, `2 · sample_length`, added to). The stage
    /// must be ready and configured for `total` buses.
    pub fn render_frame(
        &mut self,
        bus: &[f32],
        total: usize,
        sample_length: usize,
        head_pose: HeadPose,
        out: &mut [f32],
    ) {
        debug_assert_eq!(out.len(), 2 * sample_length);
        debug_assert_eq!(bus.len(), total * sample_length);
        if !self.is_ready() || self.streams.inputs.len() != total || total == 0 {
            return;
        }
        let lfe_gain = self.lfe_gain.linear();
        for i in 0..sample_length {
            let frame = &bus[i * total..(i + 1) * total];
            let mut complete = false;
            let Streams {
                inputs, lfe_waits, ..
            } = &mut self.streams;
            for (b, ((input, wait), &x)) in inputs.iter_mut().zip(lfe_waits).zip(frame).enumerate()
            {
                // The LFE's bus enters low-passed and at its level, the
                // same for the room's LFE loudspeakers and both ears; the
                // others as late as that low-pass plays it.
                let x = match (self.bus_feed.get(b), self.lfe_lp.get_mut(b)) {
                    (Some(ChannelFeed::Lfe), Some(lp)) => {
                        wait.push(0.0);
                        lp.process(x) * lfe_gain
                    }
                    _ => wait.push(x),
                };
                complete = input.push(x);
            }
            if complete {
                self.process_block(head_pose);
            }
            out[2 * i] += self.fifo[2 * self.read_pos];
            out[2 * i + 1] += self.fifo[2 * self.read_pos + 1];
            self.read_pos += 1;
        }
    }

    /// Blend `bank` in over this block, if it belongs to the resident set.
    fn take_bank(&mut self, bank: Arc<KernelBank>) {
        if !self.set.as_ref().is_some_and(|set| bank.is_of(set)) {
            self.worker.retire(Retired::Bank(bank));
            return;
        }
        if self.pending_orientation == Some(bank.orientation) {
            self.pending_orientation = None;
        }
        let old = self.bank.replace(bank);
        if let Some(prev) = self.fade_from.replace(old.expect("ready")) {
            // Two swaps in one block: the middle bank never played.
            self.worker.retire(Retired::Bank(prev));
        }
    }

    /// One completed block: analyse every bus, follow the head, sum the
    /// head kernels per ear, blend a landing bank swap, add the direct
    /// buses, then let every tail segment do this block's share of its work
    /// and add its output.
    fn process_block(&mut self, head_pose: HeadPose) {
        for input in &mut self.streams.inputs {
            self.plan.head().analyze(input);
        }
        self.streams
            .tails
            .feed(self.streams.inputs.iter().map(InputHistory::last_block));
        let set = self.set.as_ref().expect("ready");

        // Follow the head: ask for the nearest measured orientation when it
        // differs from the bank's and is not already on its way.
        if set.orientations().len() > 1 {
            let (yaw, pitch) = head_pose.yaw_pitch_deg();
            let wanted = set.nearest_orientation(yaw, pitch);
            let current = self.bank.as_ref().map(|b| b.orientation);
            // Refused while the worker's queue is full: asked again on the
            // next block. Built here with synchronous builds, and then
            // blended in below, on this very block.
            if current != Some(wanted)
                && self.pending_orientation != Some(wanted)
                && self.worker.request(|| Request::Bank {
                    set: Arc::clone(set),
                    orientation: wanted,
                })
            {
                self.pending_orientation = Some(wanted);
            }
        }
        // With the reclaimer behind, the bank being played stays until what
        // a swap retires fits in its queue.
        if self.may_take() {
            self.collect();
            if let Some(bank) = self.landed.bank.take() {
                self.take_bank(bank);
            }
        }

        let bank = self.bank.as_ref().expect("ready");
        let plan = self.plan.head();
        let Streams {
            inputs,
            tails,
            tail_banks,
            ..
        } = &mut self.streams;
        let inputs = &*inputs;
        let bus_emitter = &self.bus_emitter;
        let bus_feed = &self.bus_feed;
        for ear in 0..2 {
            let scratch = &mut self.scratch[ear];
            let out = &mut self.ear_block[ear];
            // The outgoing bank first when a swap lands, then the new one
            // ramps in over the block.
            let first = self.fade_from.as_deref().unwrap_or(bank);
            scratch.clear();
            for (input, e) in inputs.iter().zip(bus_emitter) {
                if let Some(e) = e {
                    plan.accumulate(input, first.kernels[*e][ear].head(), scratch);
                }
            }
            plan.finish(scratch, out);
            if self.fade_from.is_some() {
                scratch.clear();
                for (input, e) in inputs.iter().zip(bus_emitter) {
                    if let Some(e) = e {
                        plan.accumulate(input, bank.kernels[*e][ear].head(), scratch);
                    }
                }
                plan.finish_blend(scratch, out);
            }
            // Direct buses: the block just analysed is the one this output
            // block corresponds to, so no extra delay is needed. The LFE's
            // reaches each ear as it entered (low-passed and leveled), the
            // level being referenced to unity: the engine's scale for a
            // loudspeaker's direct sound, which the set is normalised to.
            // Any other (a dry bus, or one no emitter serves) at constant
            // power.
            for ((input, e), f) in inputs.iter().zip(bus_emitter).zip(bus_feed) {
                if e.is_none() {
                    let g = if *f == ChannelFeed::Lfe {
                        1.0
                    } else {
                        DIRECT_EAR_GAIN
                    };
                    for (o, &x) in out.iter_mut().zip(input.last_block()) {
                        *o += g * x;
                    }
                }
            }
        }
        for (segment, banks) in tail_banks.iter_mut().enumerate() {
            if tails.period_starts(segment) {
                banks.start_period(bank, |old| self.worker.retire(Retired::Bank(old)));
            }
            tails.run(
                segment,
                banks.blends(),
                |pass, bus, ear| {
                    let emitter = bus_emitter.get(bus).copied().flatten();
                    emitter.map(|e| banks.of_pass(pass).kernels[e][ear].tail(segment))
                },
                &mut self.ear_block,
            );
        }
        if let Some(old) = self.fade_from.take() {
            self.worker.retire(Retired::Bank(old));
        }
        for i in 0..BRIR_BLOCK {
            self.fifo[2 * i] = self.ear_block[0][i];
            self.fifo[2 * i + 1] = self.ear_block[1][i];
        }
        self.read_pos = 0;
    }
}

/// Synthetic sets for the stage's tests and the renderer's.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use crate::binaural::brir::{BrirLoadOptions, BrirSet, RawRoomIr};

    /// A synthetic `MultiSpeakerBRIR`-shaped set: emitters at SOFA azimuths
    /// `spk_az` (2 m, SOFA sign: left positive), views at SOFA azimuths
    /// `yaws`. Each pair is an impulse at `40 + 5·e` samples of amplitude
    /// `0.5 + 0.1·e + 0.01·o`, negated on the right ear and given a crude
    /// interaural level difference (the ear on the emitter's side is 1.5×,
    /// the other 0.5×), plus a decaying tail so the kernels span several
    /// partitions. Tails are kept whole (no floor, no length bound).
    pub(crate) fn synth_set(spk_az: &[f32], yaws: &[f32], n: usize) -> Arc<BrirSet> {
        synth_set_decay(spk_az, yaws, n, 60.0)
    }

    /// [`synth_set`] with the tail's decay constant in samples (`60` there;
    /// a long one keeps a long response from vanishing under the floor).
    pub(crate) fn synth_set_decay(
        spk_az: &[f32],
        yaws: &[f32],
        n: usize,
        decay_samples: f32,
    ) -> Arc<BrirSet> {
        let sph = |az_deg: f32, r: f32| {
            let az = az_deg.to_radians();
            [r * az.cos(), r * az.sin(), 0.0]
        };
        let emitters: Vec<[f32; 3]> = spk_az.iter().map(|&a| sph(a, 2.0)).collect();
        synth_set_at_decay(&emitters, yaws, n, decay_samples)
    }

    /// [`synth_set`] with the emitters at `emitters_sofa` (SOFA frame: `x`
    /// front, `y` left, `z` up, metres) instead of a 2 m ring: a measured
    /// room of a chosen geometry.
    pub(crate) fn synth_set_at(emitters_sofa: &[[f32; 3]], yaws: &[f32], n: usize) -> Arc<BrirSet> {
        synth_set_at_decay(emitters_sofa, yaws, n, 60.0)
    }

    fn synth_set_at_decay(
        emitters_sofa: &[[f32; 3]],
        yaws: &[f32],
        n: usize,
        decay_samples: f32,
    ) -> Arc<BrirSet> {
        let sph = |az_deg: f32, r: f32| {
            let az = az_deg.to_radians();
            [r * az.cos(), r * az.sin(), 0.0]
        };
        // The crude interaural level difference below reads the emitter's
        // side off its SOFA azimuth.
        let spk_az: Vec<f32> = emitters_sofa
            .iter()
            .map(|e| e[1].atan2(e[0]).to_degrees())
            .collect();
        let (m, r, e) = (yaws.len(), 2, spk_az.len());
        let mut ir = vec![0.0f32; m * r * e * n];
        for mi in 0..m {
            for ri in 0..r {
                for (k, &az) in spk_az.iter().enumerate() {
                    let base = ((mi * r + ri) * e + k) * n;
                    // SOFA azimuth is left-positive: `side` is +1 on the right.
                    let side = -az.to_radians().sin();
                    let ild = if ri == 0 {
                        1.0 - 0.5 * side
                    } else {
                        1.0 + 0.5 * side
                    };
                    let amp = (0.5 + 0.1 * k as f32 + 0.01 * mi as f32)
                        * ild
                        * if ri == 0 { 1.0 } else { -1.0 };
                    let d = 40 + 5 * k;
                    ir[base + d] = amp;
                    for t in 1..(n - d) {
                        let sign = if t % 2 == 0 { 1.0 } else { -0.7 };
                        ir[base + d + t] = amp * 0.3 * (-(t as f32) / decay_samples).exp() * sign;
                    }
                }
            }
        }
        let emitter: Vec<f32> = emitters_sofa.iter().flat_map(|e| *e).collect();
        let view: Vec<f32> = yaws.iter().flat_map(|&y| sph(y, 1.0)).collect();
        let raw = RawRoomIr {
            conventions: "MultiSpeakerBRIR",
            sample_rate: 48000.0,
            m,
            r,
            e,
            n,
            source_position: &[0.0, 0.0, 0.0],
            emitter_position: &emitter,
            listener_position: &[0.0, 0.0, 0.0],
            listener_view: &view,
            listener_up: &[],
            receiver_position: &[],
            data_ir: &ir,
            ir_first: 0,
            data_delay: &[],
            room_type: None,
            room_corners: None,
        };
        let opts = BrirLoadOptions {
            max_length_s: 0.0,
            tail_floor_db: 120.0,
            ..Default::default()
        };
        Arc::new(BrirSet::from_raw(&raw, 48000, &opts).unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{synth_set, synth_set_decay};
    use super::*;
    use crate::binaural::brir::BrirPair;

    /// The reference the ladder is held to: every tap on [`BRIR_BLOCK`]
    /// partitions.
    const UNIFORM: [usize; 1] = [BRIR_BLOCK];

    /// A short ladder with the shape of [`BRIR_LADDER`], for the tests that
    /// run the reference many times.
    const SMALL_LADDER: [usize; 3] = [BRIR_BLOCK, 256, 1024];

    /// Deterministic full-band noise in [−0.5, 0.5) (LCG; no rand dep).
    fn noise(len: usize, seed: u32) -> Vec<f32> {
        let mut lcg = seed;
        (0..len)
            .map(|_| {
                lcg = lcg.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (lcg >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    /// `total` virtual speakers spread around the listener, those listed in
    /// `direct` not spatialized.
    fn ring_buses(total: usize, direct: &[usize]) -> (Vec<[f64; 3]>, Vec<ChannelFeed>) {
        let positions = (0..total)
            .map(|i| {
                let a = (i as f64 + 0.5) * std::f64::consts::TAU / total as f64;
                [a.sin(), a.cos(), 0.0]
            })
            .collect();
        let feed = |i| {
            if direct.contains(&i) {
                ChannelFeed::Lfe
            } else {
                ChannelFeed::Spatialized
            }
        };
        (positions, (0..total).map(feed).collect())
    }

    /// A set with one emitter at each of `positions` and one orientation
    /// per yaw (sorted), emitter `e`'s pairs being noise of `taps[e]`
    /// samples at unit energy: as loud in the last partition as in the
    /// first, so a misplaced tail segment cannot hide under the head.
    fn noise_set(positions: &[[f64; 3]], taps: &[usize], yaws: &[f32], seed: u32) -> Arc<BrirSet> {
        let emitters = positions
            .iter()
            .map(|p| [p[0] as f32, p[1] as f32, p[2] as f32])
            .collect();
        let mut pairs = Vec::new();
        for (e, &n) in taps.iter().enumerate() {
            for o in 0..yaws.len() {
                let k = 2 * (e * yaws.len() + o) as u32;
                let ear = |k: u32| -> Vec<f32> {
                    let gain = 2.0 / (n as f32).sqrt();
                    noise(n, seed.wrapping_add(k))
                        .into_iter()
                        .map(|v| v * gain)
                        .collect()
                };
                pairs.push(BrirPair {
                    left: ear(k),
                    right: ear(k + 1),
                });
            }
        }
        let orientations = yaws.iter().map(|&y| (y, 0.0)).collect();
        Arc::new(BrirSet::from_pairs(emitters, orientations, pairs))
    }

    /// One orientation of `set` with every tap outside `span` zeroed: the
    /// part of the responses one level of a ladder convolves.
    fn span_of(set: &BrirSet, orientation: usize, span: std::ops::Range<usize>) -> Arc<BrirSet> {
        let pairs = (0..set.emitters().len())
            .map(|e| {
                let pair = set.pair(e, orientation);
                let keep = |ir: &[f32]| -> Vec<f32> {
                    ir.iter()
                        .enumerate()
                        .map(|(i, &v)| if span.contains(&i) { v } else { 0.0 })
                        .collect()
                };
                BrirPair {
                    left: keep(&pair.left),
                    right: keep(&pair.right),
                }
            })
            .collect();
        Arc::new(BrirSet::from_pairs(
            set.emitters().to_vec(),
            vec![(0.0, 0.0)],
            pairs,
        ))
    }

    /// A ready stage partitioning `set` on `ladder`.
    fn stage_on(
        ladder: &[usize],
        set: &Arc<BrirSet>,
        positions: &[[f64; 3]],
        direct: &[ChannelFeed],
    ) -> BrirStage {
        let mut stage = BrirStage::with_ladder(48000, Arc::new(|_| {}), ladder);
        stage.swap_set_in(Arc::clone(set), positions.len());
        stage.configure_buses(positions, direct, 1);
        assert!(stage.is_ready());
        stage
    }

    /// Render `bus` (interleaved, `total` wide) in frames of `sample_length`
    /// and return (left, right).
    fn render(
        stage: &mut BrirStage,
        bus: &[f32],
        total: usize,
        sample_length: usize,
        head: HeadPose,
    ) -> (Vec<f32>, Vec<f32>) {
        let mut l = Vec::new();
        let mut r = Vec::new();
        for chunk in bus.chunks(total * sample_length) {
            let n = chunk.len() / total;
            let mut out = vec![0.0f32; 2 * n];
            stage.render_frame(chunk, total, n, head, &mut out);
            for f in out.chunks_exact(2) {
                l.push(f[0]);
                r.push(f[1]);
            }
        }
        (l, r)
    }

    /// Largest sample difference between two renders, over both ears, in
    /// decibels relative to the reference's RMS level.
    fn residual_db(got: &(Vec<f32>, Vec<f32>), want: &(Vec<f32>, Vec<f32>)) -> f64 {
        assert_eq!(got.0.len(), want.0.len());
        let pairs = || {
            let left = got.0.iter().zip(&want.0);
            left.chain(got.1.iter().zip(&want.1))
        };
        let worst = pairs().fold(0.0f64, |m, (&g, &w)| m.max((g as f64 - w as f64).abs()));
        let energy: f64 = pairs().map(|(_, &w)| (w as f64) * (w as f64)).sum();
        let rms = (energy / (2 * want.0.len()) as f64).sqrt();
        assert!(rms > 1e-3, "the reference is not silent: {rms}");
        20.0 * (worst / rms).max(1e-12).log10()
    }

    /// What the ladder's output may differ from the uniform one by: rounding.
    const RESIDUAL_DB: f64 = -110.0;

    /// Virtual speakers: left (−30°), right (+30°), and a direct LFE.
    fn buses() -> (Vec<[f64; 3]>, Vec<ChannelFeed>) {
        let a = 30f64.to_radians();
        (
            vec![
                [-a.sin(), a.cos(), 0.0],
                [a.sin(), a.cos(), 0.0],
                [0.0, 1.0, 0.0],
            ],
            vec![
                ChannelFeed::Spatialized,
                ChannelFeed::Spatialized,
                ChannelFeed::Lfe,
            ],
        )
    }

    fn ready_stage(set: &Arc<BrirSet>) -> BrirStage {
        let mut stage = BrirStage::new(48000);
        stage.swap_set_in(Arc::clone(set), 3);
        let (pos, direct) = buses();
        stage.configure_buses(&pos, &direct, 1);
        stage
    }

    /// Render `frames` of `sample_length` from `bus` (interleaved, 3 wide)
    /// and return (left, right).
    fn run(
        stage: &mut BrirStage,
        bus: &[f32],
        sample_length: usize,
        head: HeadPose,
    ) -> (Vec<f32>, Vec<f32>) {
        render(stage, bus, 3, sample_length, head)
    }

    fn impulse_on(bus: usize, len: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; 3 * len];
        v[bus] = 1.0;
        v
    }

    #[test]
    fn impulse_on_a_bus_returns_its_pair_delayed_by_the_block() {
        let set = synth_set(&[30.0, -30.0], &[0.0], 700);
        let mut stage = ready_stage(&set);
        assert!(stage.is_ready());
        assert_eq!(stage.bus_emitters(), &[Some(0), Some(1), None]);
        let len = 10 * BRIR_BLOCK;
        let (l, r) = run(&mut stage, &impulse_on(1, len), 40, HeadPose::identity());
        let pair = set.pair(1, 0);
        let lat = stage.latency_samples();
        let taps = pair.taps().min(len - lat);
        assert!(taps >= 600, "the pair spans several partitions: {taps}");
        for k in 0..taps {
            assert!(
                (l[k + lat] - pair.left[k]).abs() < 1e-4,
                "left tap {k}: {} vs {}",
                l[k + lat],
                pair.left[k]
            );
            assert!((r[k + lat] - pair.right[k]).abs() < 1e-4, "right tap {k}");
        }
        assert!(
            l[..lat].iter().all(|v| v.abs() < 1e-6),
            "nothing before the latency but the transform's rounding"
        );
    }

    /// What a unit impulse on a direct bus becomes on its way in: the LFE
    /// band's low-pass at the LFE level of `db` (see `binaural::lfe`).
    fn lfe_feed(len: usize, db: f32) -> Vec<f32> {
        let mut lp = LfeFilter::new(48000);
        let mut gain = LfeGain::default();
        gain.set_db(db);
        (0..len)
            .map(|i| lp.process(if i == 0 { 1.0 } else { 0.0 }) * gain.linear())
            .collect()
    }

    /// A direct bus (the LFE) reaches both ears alike, not convolved: the
    /// LFE band's low-pass of it, at its level over the mains — +10 dB by
    /// default, then the level asked for. Before, it was the bus itself at
    /// -3 dB, full band.
    #[test]
    fn direct_bus_feeds_both_ears_low_passed_at_the_lfe_level() {
        let set = synth_set(&[30.0, -30.0], &[0.0], 300);
        for db in [crate::binaural::lfe::DEFAULT_GAIN_DB, 0.0, -6.0] {
            let mut stage = ready_stage(&set);
            stage.set_lfe_gain_db(db);
            let len = 3 * BRIR_BLOCK;
            let (l, r) = run(&mut stage, &impulse_on(2, len), 64, HeadPose::identity());
            // The block alone: the others wait for the LFE, not it for them.
            let lat = BRIR_BLOCK - 1;
            let want = lfe_feed(len - lat, db);
            assert!(l[..lat].iter().chain(&r[..lat]).all(|&v| v == 0.0));
            for (k, &w) in want.iter().enumerate() {
                assert!(
                    (l[lat + k] - w).abs() < 1e-6 && (r[lat + k] - w).abs() < 1e-6,
                    "{db} dB, sample {k}: {} {} vs {w}",
                    l[lat + k],
                    r[lat + k]
                );
            }
        }
    }

    /// A remap that keeps the streams (a new topology identity, the same
    /// buses: what any live layout republish does) leaves the LFE running:
    /// a steady tone on the direct bus comes out as it does uninterrupted.
    /// Before, the remap restarted its low-pass from rest mid-signal, a
    /// drop to nearly zero and a thump at the LFE's +10 dB. A main bus was
    /// never affected; the check covers both.
    #[test]
    fn a_remap_keeping_the_streams_keeps_the_lfe_running() {
        let set = synth_set(&[30.0, -30.0], &[0.0], 300);
        let len = 40 * BRIR_BLOCK;
        let mut bus = vec![0.0f32; 3 * len];
        for i in 0..len {
            let x = 0.3 * (std::f32::consts::TAU * 40.0 * i as f32 / 48_000.0).sin();
            bus[3 * i] = x;
            bus[3 * i + 2] = x;
        }
        let (pos, direct) = buses();
        let block = 64;
        let mut whole = ready_stage(&set);
        let (wl, wr) = run(&mut whole, &bus, block, HeadPose::identity());
        let mut remapped = ready_stage(&set);
        let (mut l, mut r) = (Vec::new(), Vec::new());
        for (k, chunk) in bus.chunks(3 * block).enumerate() {
            if k == len / block / 2 {
                remapped.configure_buses(&pos, &direct, 2);
            }
            let (cl, cr) = run(&mut remapped, chunk, block, HeadPose::identity());
            l.extend(cl);
            r.extend(cr);
        }
        for (i, (a, b)) in l.iter().chain(&r).zip(wl.iter().chain(&wr)).enumerate() {
            assert!((a - b).abs() < 1e-6, "sample {i}: {a} vs {b}");
        }
    }

    /// A bus that is the LFE's for a while comes back to its loudspeaker with
    /// nothing from before: neither an impulse still waiting for the LFE when
    /// the bus became the LFE's, nor one it had as the LFE's, which has been
    /// heard low-passed and must not come again full band.
    #[test]
    fn a_bus_back_from_the_lfe_replays_nothing() {
        let set = synth_set(&[30.0, -30.0], &[0.0], 100);
        let mut stage = BrirStage::new(48000);
        stage.install_set(Arc::clone(&set), 3);
        let (positions, lfe) = buses();
        let placed = [ChannelFeed::Spatialized; 3];
        let silence = vec![0.0f32; 3 * 4 * BRIR_BLOCK];
        let mut impulse = silence.clone();
        *impulse.last_mut().unwrap() = 1.0;
        let heard = |stage: &mut BrirStage, feed: &[ChannelFeed], bus: &[f32], id: usize| {
            stage.configure_buses(&positions, feed, id);
            let (l, r) = run(stage, bus, 64, HeadPose::identity());
            l.iter().chain(&r).fold(0.0f32, |m, v| m.max(v.abs()))
        };
        assert_eq!(heard(&mut stage, &placed, &impulse, 1), 0.0, "not yet due");
        heard(&mut stage, &lfe, &silence, 2);
        let replayed = heard(&mut stage, &placed, &silence, 3);
        assert!(replayed < 1e-6, "an impulse from before at {replayed}");
        heard(&mut stage, &lfe, &impulse, 2);
        let replayed = heard(&mut stage, &placed, &silence, 3);
        assert!(replayed < 1e-3, "the LFE's own impulse at {replayed}");
        // The same without the LFE in between: there it is due, and comes.
        heard(&mut stage, &placed, &impulse, 3);
        let due = heard(&mut stage, &placed, &silence, 3);
        assert!(due > 0.1, "the impulse at {due}");
    }

    /// A 22.2 room's LFE bus plays through its two LFE loudspeakers, each at
    /// half so that the two sum to one loudspeaker's level, and no panned
    /// bus is rendered from either of them. The bus enters low-passed and at
    /// the LFE level, as it does when it goes straight to the ears.
    #[test]
    fn a_22_2_rooms_lfe_bus_plays_through_its_lfe_loudspeakers() {
        let emitters = crate::binaural::brir::iosr_22_2_emitters(2.0);
        let pairs = (0..emitters.len())
            .map(|e| {
                let mut left = vec![0.0f32; 64];
                left[5 + e] = 1.0;
                let right = left.iter().map(|x| -x).collect();
                BrirPair { left, right }
            })
            .collect();
        let set = Arc::new(BrirSet::from_pairs(
            emitters.clone(),
            vec![(0.0, 0.0)],
            pairs,
        ));
        // The layout's buses: every loudspeaker but the two LFE ones, then
        // the LFE.
        let mut positions: Vec<[f64; 3]> = emitters
            .iter()
            .enumerate()
            .filter(|&(e, _)| e != 3 && e != 9)
            .map(|(_, p)| [p[0] as f64, p[1] as f64, p[2] as f64])
            .collect();
        positions.push([0.0, 1.0, 0.0]);
        let total = positions.len();
        let mut direct = vec![ChannelFeed::Spatialized; total];
        direct[total - 1] = ChannelFeed::Lfe;
        let mut stage = stage_on(&BRIR_LADDER, &set, &positions, &direct);
        let map = stage.bus_emitters().to_vec();
        assert_eq!(map[total - 1], Some(emitters.len()), "the LFE bus");
        let panned: Vec<usize> = (0..emitters.len()).filter(|&e| e != 3 && e != 9).collect();
        let want: Vec<Option<usize>> = panned.iter().map(|&e| Some(e)).collect();
        assert_eq!(&map[..total - 1], want.as_slice());

        let len = 3 * BRIR_BLOCK;
        let mut bus = vec![0.0f32; total * len];
        bus[total - 1] = 1.0;
        let (l, r) = render(&mut stage, &bus, total, 64, HeadPose::identity());
        // The block alone: the others wait for the LFE, not it for them.
        let lat = BRIR_BLOCK - 1;
        let feed = lfe_feed(len, crate::binaural::lfe::DEFAULT_GAIN_DB);
        let at = |i: usize, d: usize| i.checked_sub(lat + d).map_or(0.0, |k| feed[k]);
        for (i, (&x, &y)) in l.iter().zip(&r).enumerate() {
            let want = 0.5 * (at(i, 5 + 3) + at(i, 5 + 9));
            assert!(
                (x - want).abs() < 1e-5 && (y + want).abs() < 1e-5,
                "sample {i}: {x} {y}"
            );
        }
    }

    /// A direct bus that is not the LFE (a "fixed bed" speaker: a main kept
    /// out of panning) plays to both ears dry, full band and at constant
    /// power, never through a 22.2 room's LFE loudspeakers, which the LFE
    /// beside it still goes through, and is not low-passed or leveled as
    /// the LFE.
    #[test]
    fn a_dry_bus_skips_the_rooms_lfe_loudspeakers_and_the_lfe_filter() {
        let emitters = crate::binaural::brir::iosr_22_2_emitters(2.0);
        let pairs = (0..emitters.len())
            .map(|e| {
                let mut left = vec![0.0f32; 64];
                left[5 + e] = 1.0;
                let right = left.iter().map(|x| -x).collect();
                BrirPair { left, right }
            })
            .collect();
        let set = Arc::new(BrirSet::from_pairs(
            emitters.clone(),
            vec![(0.0, 0.0)],
            pairs,
        ));
        // A dry bus in front, then the LFE.
        let positions = vec![[0.0, 1.0, 0.0]; 2];
        let feed = [ChannelFeed::Dry, ChannelFeed::Lfe];
        let mut stage = stage_on(&BRIR_LADDER, &set, &positions, &feed);
        assert_eq!(
            stage.bus_emitters(),
            &[None, Some(emitters.len())],
            "the dry bus goes to both ears, the LFE through the room's"
        );

        let len = 3 * BRIR_BLOCK;
        let mut bus = vec![0.0f32; 2 * len];
        bus[0] = 1.0;
        let (l, r) = render(&mut stage, &bus, 2, 64, HeadPose::identity());
        let lat = stage.latency_samples();
        for (i, (&x, &y)) in l.iter().zip(&r).enumerate() {
            let want = if i == lat { DIRECT_EAR_GAIN } else { 0.0 };
            assert!(
                (x - want).abs() < 1e-6 && (y - want).abs() < 1e-6,
                "sample {i}: {x} {y}, want {want} in both ears"
            );
        }
    }

    /// The pair of a bus comes back whole and in place across every level of
    /// the ladder, the LFE's low-pass and `BRIR_BLOCK − 1` samples late and
    /// not one more.
    #[test]
    fn a_long_pair_comes_back_whole_at_the_head_latency() {
        let (positions, direct) = ring_buses(3, &[2]);
        let taps = 30_000;
        let set = noise_set(&positions, &[taps; 3], &[0.0], 7);
        let mut stage = stage_on(&BRIR_LADDER, &set, &positions, &direct);
        assert_eq!(stage.plan.levels_for(taps), BRIR_LADDER.len());
        assert_eq!(
            stage.latency_samples(),
            lfe::delay_samples(48_000) + BRIR_BLOCK - 1
        );
        let len = taps + 5 * BRIR_BLOCK;
        let (l, r) = render(&mut stage, &impulse_on(1, len), 3, 40, HeadPose::identity());
        let pair = set.pair(1, 0);
        let lat = stage.latency_samples();
        let peak = pair.left.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let mut before = l[..lat].iter().chain(&r[..lat]);
        assert!(before.all(|v| v.abs() < 1e-4 * peak));
        for k in 0..taps {
            assert!(
                (l[k + lat] - pair.left[k]).abs() < 1e-4 * peak,
                "left tap {k}: {} vs {}",
                l[k + lat],
                pair.left[k]
            );
            assert!(
                (r[k + lat] - pair.right[k]).abs() < 1e-4 * peak,
                "right tap {k}"
            );
        }
        assert!(l[taps + lat..].iter().all(|v| v.abs() < 1e-4 * peak));
    }

    /// The ladder gives the uniform partition's output for responses that
    /// end inside the head, exactly on a level's offset, one tap past it,
    /// at the lengths a level comes into use, and deep in the last level.
    #[test]
    fn the_ladder_output_is_the_uniform_one_whatever_the_response_length() {
        let (positions, direct) = ring_buses(3, &[1]);
        let plan = NonUniformPlan::new(&BRIR_LADDER);
        let mut lengths = vec![90, 30_000];
        for level in 1..BRIR_LADDER.len() {
            let opens = (0..).find(|&t| plan.levels_for(t) > level).unwrap();
            lengths.extend([plan.offset(level), plan.offset(level) + 1, opens - 1, opens]);
        }
        let mut layouts = std::collections::BTreeSet::new();
        for taps in lengths {
            layouts.insert(plan.levels_for(taps));
            let set = noise_set(&positions, &[taps; 3], &[0.0], taps as u32);
            let len = (taps + 3 * BRIR_LADDER[plan.levels_for(taps) - 1]).max(4096);
            let signal = noise(3 * len, 11);
            let mut uniform = stage_on(&UNIFORM, &set, &positions, &direct);
            let mut ladder = stage_on(&BRIR_LADDER, &set, &positions, &direct);
            let want = render(&mut uniform, &signal, 3, 128, HeadPose::identity());
            let got = render(&mut ladder, &signal, 3, 128, HeadPose::identity());
            let residual = residual_db(&got, &want);
            assert!(
                residual < RESIDUAL_DB,
                "{taps} taps: residual {residual:.1} dB"
            );
        }
        assert_eq!(layouts.len(), BRIR_LADDER.len(), "every layout was run");
    }

    /// Responses of different lengths in one set — one ending in each level,
    /// on its offset or past it — with a direct bus between them.
    #[test]
    fn responses_of_mixed_lengths_match_the_uniform_output() {
        let (positions, direct) = ring_buses(6, &[3]);
        let plan = NonUniformPlan::new(&BRIR_LADDER);
        let taps = [
            90,
            plan.offset(1),
            plan.offset(2) + 1,
            1,
            plan.offset(3),
            30_000,
        ];
        let set = noise_set(&positions, &taps, &[0.0], 5);
        let signal = noise(6 * 50_000, 13);
        let mut uniform = stage_on(&UNIFORM, &set, &positions, &direct);
        let mut ladder = stage_on(&BRIR_LADDER, &set, &positions, &direct);
        let want = render(&mut uniform, &signal, 6, 128, HeadPose::identity());
        let got = render(&mut ladder, &signal, 6, 128, HeadPose::identity());
        let residual = residual_db(&got, &want);
        assert!(residual < RESIDUAL_DB, "residual {residual:.1} dB");
    }

    /// Every bus count from one to eight, every third bus direct, the
    /// responses ending in each level of the ladder.
    #[test]
    fn every_bus_count_matches_the_uniform_output() {
        let plan = NonUniformPlan::new(&SMALL_LADDER);
        let lengths = [
            4000,
            50,
            plan.offset(1),
            plan.offset(1) + 1,
            plan.offset(2),
            plan.offset(2) + 1,
        ];
        assert_eq!(plan.levels_for(4000), SMALL_LADDER.len());
        for total in 1..=8 {
            let direct: Vec<usize> = (0..total).filter(|b| b % 3 == 2).collect();
            let (positions, direct) = ring_buses(total, &direct);
            let taps: Vec<usize> = (0..total).map(|b| lengths[b % lengths.len()]).collect();
            let set = noise_set(&positions, &taps, &[0.0], total as u32);
            let signal = noise(total * 9000, 17);
            let mut uniform = stage_on(&UNIFORM, &set, &positions, &direct);
            let mut ladder = stage_on(&SMALL_LADDER, &set, &positions, &direct);
            let want = render(&mut uniform, &signal, total, 128, HeadPose::identity());
            let got = render(&mut ladder, &signal, total, 128, HeadPose::identity());
            let residual = residual_db(&got, &want);
            assert!(
                residual < RESIDUAL_DB,
                "{total} buses: residual {residual:.1} dB"
            );
        }
    }

    /// The tail segments' work is laid out on the stage's own blocks, never
    /// on the host's frames: a set that uses every level of the ladder
    /// renders the same bits whatever the frame size.
    #[test]
    fn host_chunking_does_not_change_the_output() {
        let (positions, direct) = ring_buses(3, &[2]);
        let taps = 30_000;
        let set = noise_set(&positions, &[taps; 3], &[0.0], 3);
        let signal = noise(3 * (taps + 2 * 8192), 0x1234_5678);
        let mut reference = stage_on(&BRIR_LADDER, &set, &positions, &direct);
        assert_eq!(reference.plan.levels_for(taps), BRIR_LADDER.len());
        let want = render(&mut reference, &signal, 3, 40, HeadPose::identity());
        assert!(want.0.iter().any(|&v| v != 0.0));
        for frame in [1, 127, 128, 1000, 20_000] {
            let mut stage = stage_on(&BRIR_LADDER, &set, &positions, &direct);
            let got = render(&mut stage, &signal, 3, frame, HeadPose::identity());
            assert!(got == want, "frames of {frame} samples changed the output");
        }
    }

    /// A cleared stage is the stage fresh from its load: whatever it rendered
    /// before, the next signal comes out bit for bit as a stage that never
    /// heard anything renders it, through every level of the ladder, and
    /// silence comes out as silence. Cleared mid-block too: a seek does not
    /// wait for a block boundary.
    #[test]
    fn a_cleared_stage_renders_as_a_fresh_one() {
        let (positions, direct) = ring_buses(3, &[2]);
        let taps = 30_000;
        let set = noise_set(&positions, &[taps; 3], &[0.0], 3);
        let signal = noise(3 * (taps + 2 * 8192), 0x1234_5678);
        let mut fresh = stage_on(&BRIR_LADDER, &set, &positions, &direct);
        assert_eq!(fresh.plan.levels_for(taps), BRIR_LADDER.len());
        let want = render(&mut fresh, &signal, 3, 40, HeadPose::identity());
        assert!(want.0.iter().any(|&v| v != 0.0));

        for before in [3 * 40, 3 * (2 * 8192 + 77)] {
            let mut stage = stage_on(&BRIR_LADDER, &set, &positions, &direct);
            render(
                &mut stage,
                &noise(before, 0x0bad_cafe),
                3,
                40,
                HeadPose::identity(),
            );
            stage.clear_history();
            let got = render(&mut stage, &signal, 3, 40, HeadPose::identity());
            assert!(
                got == want,
                "{} samples before the clear changed the output",
                before / 3
            );

            render(
                &mut stage,
                &noise(before, 0x0bad_cafe),
                3,
                40,
                HeadPose::identity(),
            );
            stage.clear_history();
            let silence = vec![0.0f32; 3 * (taps + 8192)];
            let (l, r) = render(&mut stage, &silence, 3, 40, HeadPose::identity());
            assert!(
                l.iter().chain(&r).all(|&v| v == 0.0),
                "the tail of what played before the clear rang on"
            );
        }
    }

    /// Render frames of [`BRIR_BLOCK`] samples, the head at `yaw(frame)`
    /// degrees: with synchronous builds a turn lands on the block of the
    /// frame that makes it.
    fn render_turning(
        stage: &mut BrirStage,
        bus: &[f32],
        total: usize,
        yaw: impl Fn(usize) -> f32,
    ) -> (Vec<f32>, Vec<f32>) {
        stage.set_synchronous_builds(true);
        let mut l = Vec::new();
        let mut r = Vec::new();
        for (frame, chunk) in bus.chunks(total * BRIR_BLOCK).enumerate() {
            let head = HeadPose::from_euler_deg(yaw(frame), 0.0, 0.0);
            let (fl, fr) = render(stage, chunk, total, BRIR_BLOCK, head);
            l.extend(fl);
            r.extend(fr);
        }
        (l, r)
    }

    /// What a head turn means level by level: the head ramps to the new
    /// orientation over the block the bank lands on, each tail segment over
    /// the first [`BRIR_BLOCK`] samples of the first of its output blocks
    /// whose period starts on that block or later. Rebuilt here from the
    /// uniform reference run on each level's taps alone, for each
    /// orientation, and held to the same residual as a head at rest.
    #[test]
    fn a_head_turn_ramps_each_level_at_its_next_period() {
        let (positions, direct) = ring_buses(2, &[]);
        let plan = NonUniformPlan::new(&SMALL_LADDER);
        let taps = 4000;
        let levels = plan.levels_for(taps);
        assert_eq!(levels, SMALL_LADDER.len());
        let set = noise_set(&positions, &[taps; 2], &[0.0, 20.0], 23);
        let blocks = 96;
        let signal = noise(2 * blocks * BRIR_BLOCK, 29);
        // Per level and orientation: that level's share of the output.
        let shares: Vec<[(Vec<f32>, Vec<f32>); 2]> = (0..levels)
            .map(|level| {
                let end = if level + 1 < levels {
                    plan.offset(level + 1)
                } else {
                    taps
                };
                [0, 1].map(|orientation| {
                    let only = span_of(&set, orientation, plan.offset(level)..end);
                    let mut uniform = stage_on(&UNIFORM, &only, &positions, &direct);
                    render(&mut uniform, &signal, 2, BRIR_BLOCK, HeadPose::identity())
                })
            })
            .collect();
        for turn in [0, 1, 6, 7, 8, 13] {
            let mut stage = stage_on(&SMALL_LADDER, &set, &positions, &direct);
            let got = render_turning(&mut stage, &signal, 2, |frame| {
                if frame >= turn { 18.0 } else { 0.0 }
            });
            assert_eq!(stage.bank_orientation(), Some(1));
            let mut want = (vec![0.0f32; got.0.len()], vec![0.0f32; got.0.len()]);
            for (level, [from, to]) in shares.iter().enumerate() {
                // First block (counted from 0) whose output ramps to the new
                // bank; block `c` is read from output sample `128·c + 127`.
                let period = SMALL_LADDER[level] / BRIR_BLOCK;
                let first = if level == 0 {
                    turn
                } else {
                    (turn + 1).div_ceil(period) * period - 1 + period
                };
                let start = BRIR_BLOCK * first + BRIR_BLOCK - 1;
                let ramp = |n: usize| {
                    if n < start {
                        0.0
                    } else {
                        ((n - start + 1) as f32 / BRIR_BLOCK as f32).min(1.0)
                    }
                };
                for n in 0..want.0.len() {
                    want.0[n] += from.0[n] + (to.0[n] - from.0[n]) * ramp(n);
                    want.1[n] += from.1[n] + (to.1[n] - from.1[n]) * ramp(n);
                }
            }
            let residual = residual_db(&got, &want);
            assert!(
                residual < RESIDUAL_DB,
                "turn on block {turn}: residual {residual:.1} dB"
            );
        }
    }

    /// Against the uniform reference making the same turns: the same output
    /// until the first bank lands, and again once the last tail segment has
    /// taken the last bank — through two turns on consecutive blocks (the
    /// tail segments never play the bank in between) and one more while the
    /// largest segment is still on its way.
    #[test]
    fn head_turns_settle_on_the_uniform_output() {
        let (positions, direct) = ring_buses(3, &[1]);
        let taps = 30_000;
        let set = noise_set(&positions, &[taps; 3], &[0.0, 20.0, 40.0], 31);
        let yaw = |frame: usize| match frame {
            0..5 => 0.0,
            5 => 18.0,
            6..70 => 38.0,
            _ => 0.0,
        };
        let last_turn: usize = 70;
        let period = BRIR_LADDER[BRIR_LADDER.len() - 1] / BRIR_BLOCK;
        // The first block after the largest segment's ramp.
        let settled = (last_turn + 1).div_ceil(period) * period + period;
        let blocks = settled + taps / BRIR_BLOCK + 8;
        let signal = noise(3 * blocks * BRIR_BLOCK, 37);
        let mut uniform = stage_on(&UNIFORM, &set, &positions, &direct);
        let mut ladder = stage_on(&BRIR_LADDER, &set, &positions, &direct);
        let want = render_turning(&mut uniform, &signal, 3, yaw);
        let got = render_turning(&mut ladder, &signal, 3, yaw);
        assert_eq!(uniform.bank_orientation(), Some(0));
        assert_eq!(ladder.bank_orientation(), Some(0));
        assert!(got.0.iter().chain(&got.1).all(|v| v.is_finite()));
        let part = |x: &(Vec<f32>, Vec<f32>), range: std::ops::Range<usize>| {
            (x.0[range.clone()].to_vec(), x.1[range].to_vec())
        };
        // Block `c` is read from output sample `128·c + 127`.
        let before = 0..BRIR_BLOCK * 5 + BRIR_BLOCK - 1;
        let after = BRIR_BLOCK * settled + BRIR_BLOCK - 1..want.0.len();
        for range in [before, after.clone()] {
            let residual = residual_db(&part(&got, range.clone()), &part(&want, range.clone()));
            assert!(
                residual < RESIDUAL_DB,
                "samples {range:?}: residual {residual:.1} dB"
            );
        }
        // One block earlier the largest segment is still ramping.
        let early = after.start - BRIR_BLOCK..after.end;
        assert!(residual_db(&part(&got, early.clone()), &part(&want, early)) > RESIDUAL_DB);
    }

    /// A new set, then a relayout, in the middle of a stream: both restart
    /// the ladder's streams as they restart the uniform ones.
    #[test]
    fn a_set_swap_and_a_relayout_match_the_uniform_output() {
        let (positions, direct) = ring_buses(3, &[2]);
        let (wide_positions, wide_direct) = ring_buses(4, &[0]);
        let first = noise_set(&positions, &[30_000; 3], &[0.0], 41);
        let second = noise_set(&wide_positions, &[9000, 500, 12_000, 20], &[0.0], 43);
        let run = |ladder: &[usize]| {
            let mut stage = stage_on(ladder, &first, &positions, &direct);
            let head = HeadPose::identity();
            let mut out = render(&mut stage, &noise(3 * 40_000, 47), 3, 100, head);
            let generation = stage.set_generation();
            stage.swap_set_in(Arc::clone(&second), 3);
            stage.configure_buses(&positions, &direct, 1);
            assert_eq!(stage.set_generation(), generation + 1);
            let next = render(&mut stage, &noise(3 * 20_000, 53), 3, 100, head);
            out.0.extend(next.0);
            out.1.extend(next.1);
            stage.configure_buses(&wide_positions, &wide_direct, 2);
            assert_eq!(stage.bus_emitters().len(), 4);
            let next = render(&mut stage, &noise(4 * 20_000, 59), 4, 100, head);
            out.0.extend(next.0);
            out.1.extend(next.1);
            out
        };
        let want = run(&UNIFORM);
        let got = run(&BRIR_LADDER);
        let residual = residual_db(&got, &want);
        assert!(residual < RESIDUAL_DB, "residual {residual:.1} dB");
    }

    #[test]
    fn head_turn_switches_to_the_nearest_orientation() {
        // Views at SOFA −20, 0, +20 → renderer yaws +20, 0, −20 → sorted
        // indices 0 (−20), 1 (0), 2 (+20).
        let set = synth_set(&[30.0, -30.0], &[-20.0, 0.0, 20.0], 400);
        let mut stage = ready_stage(&set);
        assert_eq!(stage.bank_orientation(), Some(1));
        // Turn right by 18°: nearest is +20 (index 2). The bank comes from
        // the worker; keep rendering silence until it lands.
        let head = HeadPose::from_euler_deg(18.0, 0.0, 0.0);
        let silence = vec![0.0f32; 3 * BRIR_BLOCK];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while stage.bank_orientation() != Some(2) {
            assert!(
                std::time::Instant::now() < deadline,
                "bank for orientation 2 never landed"
            );
            let _ = run(&mut stage, &silence, BRIR_BLOCK, head);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Once the swap has played out, an impulse yields the new pair.
        let _ = run(&mut stage, &silence, BRIR_BLOCK, head);
        let len = 8 * BRIR_BLOCK;
        let (l, _) = run(&mut stage, &impulse_on(0, len), 40, head);
        let pair = set.pair(0, 2);
        let lat = stage.latency_samples();
        let taps = pair.taps().min(len - lat);
        assert!(taps >= 300, "{taps}");
        for k in 0..taps {
            assert!((l[k + lat] - pair.left[k]).abs() < 1e-4, "tap {k}");
        }
        assert!(l.iter().all(|v| v.is_finite()));
    }

    /// With synchronous builds (offline renders) the bank for a new head
    /// orientation is built in the block that asks for it and starts
    /// blending in there, instead of whenever the worker delivers it.
    #[test]
    fn synchronous_builds_turn_the_head_on_the_requesting_block() {
        let set = synth_set(&[30.0, -30.0], &[-20.0, 0.0, 20.0], 400);
        let mut stage = ready_stage(&set);
        stage.set_synchronous_builds(true);
        assert_eq!(stage.bank_orientation(), Some(1));
        let head = HeadPose::from_euler_deg(18.0, 0.0, 0.0);
        let silence = vec![0.0f32; 3 * BRIR_BLOCK];
        let _ = run(&mut stage, &silence, BRIR_BLOCK, head);
        assert_eq!(stage.bank_orientation(), Some(2));
    }

    /// A synchronous load has reported its outcome by the time
    /// `ensure_loaded` returns; a failed one leaves the stage unready (the
    /// cascade then runs on the HRTF stage, as it does live).
    #[test]
    fn a_synchronous_load_reports_before_returning() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<BrirStatus>::new()));
        let sink_seen = Arc::clone(&seen);
        let mut stage = BrirStage::with_status_sink(
            48000,
            Arc::new(move |s| sink_seen.lock().unwrap().push(s)),
        );
        stage.set_synchronous_builds(true);
        stage.ensure_loaded(
            &"/nonexistent.sofa".into(),
            &BrirLoadOptions::default(),
            0,
            3,
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].path, "/nonexistent.sofa");
        assert!(seen[0].loaded.is_none());
        assert!(seen[0].error.is_some());
        assert!(!stage.is_ready());
    }

    /// A move of the file generation loads the same name again: a file
    /// replaced under its name is read anew; steady state asks nothing.
    #[test]
    fn a_replaced_file_is_loaded_again() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<BrirStatus>::new()));
        let sink_seen = Arc::clone(&seen);
        let mut stage = BrirStage::with_status_sink(
            48000,
            Arc::new(move |s| sink_seen.lock().unwrap().push(s)),
        );
        stage.set_synchronous_builds(true);
        let opts = BrirLoadOptions::default();
        stage.ensure_loaded(&"/nonexistent.sofa".into(), &opts, 0, 3);
        stage.ensure_loaded(&"/nonexistent.sofa".into(), &opts, 0, 3);
        assert_eq!(seen.lock().unwrap().len(), 1, "steady state");
        stage.ensure_loaded(&"/nonexistent.sofa".into(), &opts, 1, 3);
        assert_eq!(seen.lock().unwrap().len(), 2, "read again");
    }

    #[test]
    fn unready_stage_is_silent_and_reports_its_latency() {
        let mut stage = BrirStage::new(48000);
        assert!(!stage.is_ready());
        assert_eq!(
            stage.latency_samples(),
            lfe::delay_samples(48_000) + BRIR_BLOCK - 1
        );
        let mut out = vec![0.0f32; 80];
        stage.render_frame(&[1.0; 120], 3, 40, HeadPose::identity(), &mut out);
        assert!(out.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn a_new_set_is_adopted_and_the_old_one_retired() {
        let a = synth_set(&[30.0, -30.0], &[0.0], 300);
        let b = synth_set(&[0.0], &[0.0], 300);
        let mut stage = ready_stage(&a);
        let g = stage.set_generation();
        stage.swap_set_in(Arc::clone(&b), 3);
        let (pos, direct) = buses();
        stage.configure_buses(&pos, &direct, 1);
        assert_eq!(stage.set_generation(), g + 1);
        // One emitter now: both spatialized buses render from it.
        assert_eq!(stage.bus_emitters(), &[Some(0), Some(0), None]);
        assert_eq!(Arc::strong_count(&b), 2, "the stage holds the new set");
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let since = std::time::Instant::now();
        while !done() {
            assert!(
                since.elapsed() < std::time::Duration::from_secs(600),
                "still waiting: {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn key_of(path: &str) -> LoadKey {
        LoadKey {
            path: path.into(),
            opts: BrirLoadOptions::default(),
            file_generation: 0,
        }
    }

    fn loaded_as(
        plan: &NonUniformPlan,
        path: &str,
        set: &Arc<BrirSet>,
        buses: usize,
    ) -> LoadOutcome {
        let bank = Arc::new(build_bank(plan, set, 0));
        LoadOutcome {
            key: key_of(path),
            loaded: Some(Loaded {
                streams: Streams::new(
                    plan,
                    set.max_taps(),
                    &bank,
                    buses,
                    lfe::delay_samples(48_000),
                ),
                set: Arc::clone(set),
                bank,
            }),
        }
    }

    /// What has been built and not taken yet: a bank does not replace a set,
    /// nor a set a bank, and the newer of two of a kind stays. Of two
    /// requests, a load is never given up for a bank.
    #[test]
    fn a_waiting_set_survives_a_bank_and_a_queued_load_too() {
        let plan = NonUniformPlan::new(&SMALL_LADDER);
        let set = synth_set(&[30.0, -30.0], &[0.0, 20.0], 400);
        let a_set = |path: &str| Built {
            load: Some(loaded_as(&plan, path, &set, 3)),
            bank: None,
        };
        let a_failure = |path: &str| Built {
            load: Some(LoadOutcome {
                key: key_of(path),
                loaded: None,
            }),
            bank: None,
        };
        let a_bank = |orientation| Built {
            load: None,
            bank: Some(Arc::new(build_bank(&plan, &set, orientation))),
        };
        let held = |built: &Built| {
            (
                built.load.as_ref().map(|l| l.key.path.to_string()),
                built.bank.as_ref().map(|b| b.orientation),
            )
        };
        let both = Builder::merge(a_set("a"), a_bank(0));
        assert_eq!(held(&both), (Some("a".into()), Some(0)));
        let newer_bank = Builder::merge(both, a_bank(1));
        assert_eq!(held(&newer_bank), (Some("a".into()), Some(1)));
        let newer_set = Builder::merge(newer_bank, a_set("b"));
        assert_eq!(held(&newer_set), (Some("b".into()), Some(1)));
        let failure = Builder::merge(newer_set, a_failure("c"));
        assert_eq!(held(&failure), (Some("c".into()), Some(1)));
        assert!(failure.load.unwrap().loaded.is_none(), "the newer outcome");

        let load = |path: &str| Request::Load {
            key: key_of(path),
            buses: 3,
        };
        let bank = |orientation| Request::Bank {
            set: Arc::clone(&set),
            orientation,
        };
        let kept = |older, newer| match Builder::coalesce(older, newer) {
            Request::Load { key, .. } => key.path.to_string(),
            Request::Bank { orientation, .. } => format!("bank {orientation}"),
        };
        assert_eq!(kept(load("a"), load("b")), "b");
        assert_eq!(kept(load("a"), bank(0)), "a");
        assert_eq!(kept(bank(0), load("b")), "b");
        assert_eq!(kept(bank(0), bank(1)), "bank 1");
    }

    /// A set that lands during a frame is found by the next block, which
    /// has no use for it: it is adopted at the start of the next frame.
    #[test]
    fn a_set_found_by_a_block_is_adopted_on_the_next_frame() {
        let a = synth_set(&[30.0, -30.0], &[0.0], 300);
        let b = synth_set(&[0.0], &[0.0], 300);
        let mut stage = ready_stage(&a);
        let path: Arc<str> = "/nonexistent.sofa".into();
        // As asked for already, with nothing under way.
        stage.key = Some(key_of(&path));
        let generation = stage.set_generation();
        stage.landed.load = Some(loaded_as(&stage.plan, &path, &b, 3));
        let silence = vec![0.0f32; 3 * BRIR_BLOCK];
        let _ = run(&mut stage, &silence, BRIR_BLOCK, HeadPose::identity());
        assert_eq!(stage.set_generation(), generation);
        assert!(Arc::ptr_eq(stage.set().unwrap(), &a));
        stage.ensure_loaded(&path, &BrirLoadOptions::default(), 0, 3);
        assert_eq!(stage.set_generation(), generation + 1);
        assert!(Arc::ptr_eq(stage.set().unwrap(), &b));
    }

    /// A set that lands for a file, options or a reading of the file no
    /// longer wanted is not adopted: the set that plays stays, and the one
    /// wanted is adopted when it lands.
    #[test]
    fn a_set_no_longer_wanted_is_not_adopted() {
        let a = synth_set(&[30.0, -30.0], &[0.0], 400);
        let b = synth_set(&[30.0, -30.0], &[0.0], 300);
        let mut stage = ready_stage(&a);
        let path: Arc<str> = "/nonexistent.sofa".into();
        let opts = BrirLoadOptions::default();
        let wanted = |stage: &BrirStage| loaded_as(&stage.plan, &path, &b, 3);
        // As asked for already: nothing lands but what is put there.
        stage.key = Some(LoadKey {
            file_generation: 1,
            ..key_of(&path)
        });
        let generation = stage.set_generation();

        let mut other_file = loaded_as(&stage.plan, "/other.sofa", &b, 3);
        other_file.key.file_generation = 1;
        let mut other_options = wanted(&stage);
        other_options.key.file_generation = 1;
        other_options.key.opts.max_length_s = opts.max_length_s + 1.0;
        let other_reading = wanted(&stage);
        assert_eq!(other_reading.key.file_generation, 0);
        // Nor is the failure of a load given up since the end of the set.
        let other_failure = LoadOutcome {
            key: key_of("/other.sofa"),
            loaded: None,
        };
        for stale in [other_file, other_options, other_reading, other_failure] {
            stage.landed.load = Some(stale);
            stage.ensure_loaded(&path, &opts, 1, 3);
            assert!(stage.landed.load.is_none(), "not left for later either");
            assert_eq!(stage.set_generation(), generation);
            assert!(Arc::ptr_eq(stage.set().unwrap(), &a));
        }

        let mut right = wanted(&stage);
        right.key.file_generation = 1;
        stage.landed.load = Some(right);
        stage.ensure_loaded(&path, &opts, 1, 3);
        assert_eq!(stage.set_generation(), generation + 1);
        assert!(Arc::ptr_eq(stage.set().unwrap(), &b));
    }

    /// A file that cannot be used leaves the stage without a set, as the
    /// status says, whether the load runs here or on the worker; the next
    /// set that lands plays, and the head is followed again, also when it
    /// had asked for an orientation behind the load that failed.
    #[test]
    fn a_failed_load_gives_up_the_resident_set() {
        let set = synth_set(&[30.0, -30.0], &[-20.0, 0.0, 20.0], 400);
        let opts = BrirLoadOptions::default();
        let path: Arc<str> = "/nonexistent.sofa".into();
        let silence = vec![0.0f32; 3 * BRIR_BLOCK];
        let head = HeadPose::from_euler_deg(18.0, 0.0, 0.0);
        for synchronous in [true, false] {
            let mut stage = ready_stage(&set);
            stage.set_synchronous_builds(synchronous);
            let since = std::time::Instant::now();
            loop {
                stage.ensure_loaded(&path, &opts, 0, 3);
                if !stage.is_ready() {
                    break;
                }
                assert!(!synchronous, "lost on the frame that asks");
                assert!(since.elapsed() < std::time::Duration::from_secs(600));
                if stage.pending_orientation.is_none() {
                    let _ = run(&mut stage, &silence, BRIR_BLOCK, head);
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert!(!stage.is_ready());
            assert!(stage.set().is_none() && stage.bank_orientation().is_none());
            assert_eq!(stage.pending_orientation, None);
            // Nothing more is asked.
            stage.ensure_loaded(&path, &opts, 0, 3);
            assert!(!stage.load_due && !stage.is_ready());
            let (l, r) = run(&mut stage, &impulse_on(0, 512), BRIR_BLOCK, head);
            assert!(l.iter().chain(&r).all(|&v| v == 0.0), "it plays nothing");

            stage.swap_set_in(Arc::clone(&set), 3);
            let (pos, direct) = buses();
            stage.configure_buses(&pos, &direct, 1);
            while stage.bank_orientation() != Some(2) {
                assert!(since.elapsed() < std::time::Duration::from_secs(600));
                let _ = run(&mut stage, &silence, BRIR_BLOCK, head);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }

    /// A bank whose set is gone is never taken for one of a set made since,
    /// which would otherwise often stand at the very same address.
    #[test]
    fn a_bank_outliving_its_set_belongs_to_no_other() {
        let set = || synth_set(&[30.0, -30.0], &[0.0], 300);
        let first = set();
        let bank = build_bank(&NonUniformPlan::new(&BRIR_LADDER), &first, 0);
        assert!(bank.is_of(&first));
        drop(first);
        for _ in 0..64 {
            assert!(!bank.is_of(&set()));
        }
    }

    /// Requests the full queue refuses, with the worker held up: the load
    /// and the orientation last wanted are asked again, and end up served
    /// (the load by failing, which ends the set).
    #[test]
    fn refused_requests_are_asked_again() {
        let gate = Arc::new(std::sync::Mutex::new(()));
        let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink: BrirStatusSink = {
            let (gate, seen) = (Arc::clone(&gate), Arc::clone(&seen));
            let reached = Arc::clone(&reached);
            Arc::new(move |s| {
                reached.store(true, std::sync::atomic::Ordering::Release);
                drop(gate.lock().unwrap());
                seen.lock().unwrap().push(s.path);
            })
        };
        let mut stage = BrirStage::with_status_sink(48000, sink);
        let set = synth_set(&[30.0, -30.0], &[-20.0, 0.0, 20.0], 400);
        stage.swap_set_in(Arc::clone(&set), 3);
        let (pos, direct) = buses();
        stage.configure_buses(&pos, &direct, 1);
        let opts = BrirLoadOptions::default();

        let held = gate.lock().unwrap();
        let mut path: Arc<str> = "/nonexistent/first.sofa".into();
        stage.ensure_loaded(&path, &opts, 0, 3);
        // From here on the worker empties the queue no more.
        wait_for("the worker to be held up", || {
            reached.load(std::sync::atomic::Ordering::Acquire)
        });
        for change in 0..=crate::stage_worker::REQUEST_CAPACITY {
            assert!(!stage.load_due, "refused after {change}");
            // Each change retires the key before it.
            wait_for("the reclaimer", || stage.worker.has_room());
            path = format!("/nonexistent/{change}.sofa").into();
            stage.ensure_loaded(&path, &opts, 0, 3);
        }
        assert!(stage.load_due, "the queue is full");
        let head = HeadPose::from_euler_deg(18.0, 0.0, 0.0);
        let silence = vec![0.0f32; 3 * BRIR_BLOCK];
        let _ = run(&mut stage, &silence, BRIR_BLOCK, head);
        assert_eq!(stage.pending_orientation, None, "refused, not pending");
        drop(held);

        let last = |path: &str| seen.lock().unwrap().last().is_some_and(|p| p == path);
        let since = std::time::Instant::now();
        while stage.load_due {
            assert!(since.elapsed() < std::time::Duration::from_secs(600));
            // Its outcome does not land before the call is over.
            let held = gate.lock().unwrap();
            stage.ensure_loaded(&path, &opts, 0, 3);
            assert!(stage.is_ready());
            drop(held);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        wait_for("the last load", || last(&path));
        while stage.bank_orientation() != Some(2) {
            assert!(since.elapsed() < std::time::Duration::from_secs(600));
            let _ = run(&mut stage, &silence, BRIR_BLOCK, head);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        while stage.is_ready() {
            assert!(since.elapsed() < std::time::Duration::from_secs(600));
            stage.ensure_loaded(&path, &opts, 0, 3);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // The load under way, the last one queued, the last one wanted: the
        // full queue is all one build merges.
        let queued = crate::stage_worker::REQUEST_CAPACITY - 1;
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "/nonexistent/first.sofa".to_string(),
                format!("/nonexistent/{queued}.sofa"),
                path.to_string(),
            ]
        );
    }

    /// The reclaimer stalled under a turning head: the stage keeps the bank
    /// it plays while a swap may not fit, takes the last one once there is
    /// room, and with only the reserve free retires no more than [`Retired`]
    /// says, for a bank as for a set. An offline render does not wait.
    #[test]
    fn a_stalled_reclaimer_holds_the_bank_and_the_reserve_is_enough() {
        use crate::stage_worker::{RETIRE_CAPACITY, RETIRE_RESERVE};
        let (positions, direct) = ring_buses(2, &[]);
        let set = noise_set(&positions, &[30_000; 2], &[0.0, 20.0], 61);
        // Holds up the worker as it reports a load, before its outcome lands.
        let gate = Arc::new(std::sync::Mutex::new(()));
        let sink: BrirStatusSink = {
            let gate = Arc::clone(&gate);
            Arc::new(move |_| drop(gate.lock().unwrap()))
        };
        let mut queue = None;
        let mut stage = BrirStage::on_worker(48000, &BRIR_LADDER, |builder| {
            StageWorker::with_reclaimer(builder, sink, |rx| {
                queue = Some(rx);
                std::thread::current()
            })
        });
        let mut queue = queue.expect("the queue");
        stage.swap_set_in(Arc::clone(&set), 2);
        stage.configure_buses(&positions, &direct, 1);
        assert_eq!(stage.streams.tail_banks.len(), BRIR_LADDER.len() - 1);
        let signal = noise(2 * BRIR_BLOCK, 67);
        let head = |o: usize| HeadPose::from_euler_deg(o as f32 * 20.0, 0.0, 0.0);
        let block = |stage: &mut BrirStage, o: usize| {
            let out = render(stage, &signal, 2, BRIR_BLOCK, head(o));
            assert!(out.0.iter().any(|&v| v != 0.0), "the stage plays on");
        };
        let bank = |o| Arc::new(build_bank(&NonUniformPlan::new(&BRIR_LADDER), &set, o));
        let banks = [bank(0), bank(1), bank(0)];
        // One slot short of the reserve: freeing one leaves exactly that.
        let fill = |stage: &mut BrirStage| {
            while stage.worker.has_room() {
                stage.worker.retire(Retired::Bank(Arc::clone(&banks[0])));
            }
        };

        // Past the latency of fresh streams, so that every block after it is
        // heard. The head faces the bank being played: no swap is asked for.
        let settle = |stage: &mut BrirStage| {
            let facing = head(stage.bank_orientation().unwrap());
            for _ in 0..stage.latency_samples().div_ceil(BRIR_BLOCK) {
                render(stage, &signal, 2, BRIR_BLOCK, facing);
            }
        };
        settle(&mut stage);

        // Held back, then taken: the first block asks the worker for it.
        fill(&mut stage);
        block(&mut stage, 1);
        wait_for("a bank", || stage.worker.has_landed());
        for _ in 0..4 {
            block(&mut stage, 1);
            assert_eq!(stage.bank_orientation(), Some(0), "held");
        }
        assert_eq!(stage.worker.leaked(), 0);
        while queue.try_recv().is_some() {}
        block(&mut stage, 1);
        assert_eq!(stage.bank_orientation(), Some(1));

        // Every tail segment on its way from one bank to another: a swap on
        // every block, three banks in turn, so that each segment starts each
        // of its periods on another bank than the one before.
        let period = BRIR_LADDER[BRIR_LADDER.len() - 1] / BRIR_BLOCK;
        for b in 0..3 * period {
            stage.landed.bank = Some(Arc::clone(&banks[b % 3]));
            let o = banks[b % 3].orientation;
            // On its way: the block does not ask the worker for it.
            stage.pending_orientation = Some(o);
            block(&mut stage, o);
            while queue.try_recv().is_some() {}
        }
        let tails = &stage.streams.tail_banks;
        assert!(tails.iter().all(TailBanks::blends));

        // One more swap on the reserve, then every segment catches up while
        // nothing is freed.
        fill(&mut stage);
        drop(queue.try_recv());
        let other = 1 - stage.bank_orientation().unwrap();
        let wanted = Arc::clone(&set);
        assert!(stage.worker.request(|| Request::Bank {
            set: wanted,
            orientation: other
        }));
        wait_for("a bank", || stage.worker.has_landed());
        stage.pending_orientation = Some(other);
        for _ in 0..3 * period {
            block(&mut stage, other);
            assert_eq!(stage.bank_orientation(), Some(other), "on the reserve");
        }
        assert_eq!(stage.worker.leaked(), 0);
        let filled = RETIRE_CAPACITY - RETIRE_RESERVE;
        let retired = std::iter::from_fn(|| queue.try_recv()).count() - filled;
        assert_eq!(
            retired, 8,
            "the box, the bank faded out, and two banks per tail level"
        );

        // A set, taken on the reserve too: a change of key, what it adopts.
        // The loads these changes ask for land nothing meanwhile.
        let held = gate.lock().unwrap();
        fill(&mut stage);
        drop(queue.try_recv());
        stage.landed.load = Some(loaded_as(&stage.plan, "/nonexistent.sofa", &set, 2));
        let generation = stage.set_generation();
        let (opts, path) = (BrirLoadOptions::default(), "/nonexistent.sofa".into());
        stage.key = Some(LoadKey {
            path: "before.sofa".into(),
            opts,
            file_generation: 0,
        });
        stage.ensure_loaded(&path, &opts, 0, 2);
        assert_eq!(stage.set_generation(), generation + 1);
        let retired = std::iter::from_fn(|| queue.try_recv()).count() - filled;
        assert_eq!(retired, 5, "two keys, the set, its bank, its streams");

        // The same change ending in a failure, a swap under way: no more.
        fill(&mut stage);
        drop(queue.try_recv());
        stage.fade_from = Some(Arc::clone(&banks[0]));
        stage.landed.load = Some(LoadOutcome {
            key: key_of("/nonexistent.sofa"),
            loaded: None,
        });
        stage.key = Some(key_of("before.sofa"));
        stage.ensure_loaded(&path, &opts, 0, 2);
        assert!(!stage.is_ready());
        assert_eq!(stage.worker.leaked(), 0);
        let retired = std::iter::from_fn(|| queue.try_recv()).count() - filled;
        assert_eq!(
            retired, 6,
            "two keys, the set, its bank and the one fading out, its streams"
        );
        stage.swap_set_in(Arc::clone(&set), 2);
        stage.configure_buses(&positions, &direct, 1);

        drop(held);
        settle(&mut stage);

        // Offline: no room at all, and the head turns all the same.
        stage.set_synchronous_builds(true);
        for _ in 0..RETIRE_CAPACITY {
            stage.worker.retire(Retired::Bank(Arc::clone(&banks[0])));
        }
        let before = stage.bank_orientation().unwrap();
        block(&mut stage, 1 - before);
        assert_eq!(stage.bank_orientation(), Some(1 - before));
        assert_eq!(stage.worker.leaked(), 0);
    }

    /// Cost per block for a realistic bus count — 12 virtual speakers, 11
    /// convolved and the LFE — with responses of a quarter of a second to two
    /// seconds, on the uniform partition and on the ladder, the head at rest
    /// and turning (a bank swap every seven blocks, some fifty a second,
    /// which keeps every tail segment ramping). Prints per case the
    /// partitions per level, the resident size of one orientation's bank
    /// and of the streams, and the mean and worst block time. The cases are
    /// run in interleaved rounds and the best round of each is printed: on a
    /// shared machine a block reads long, never short. Manual, on a quiet
    /// core:
    /// `cargo test --release -p renderer --lib -- --ignored --nocapture brir_stage::tests::block_burst_timing`.
    #[test]
    #[ignore = "timing printout for a release build; not a gate"]
    fn block_burst_timing() {
        const BUSES: usize = 12;
        const ROUNDS: usize = 5;
        const WARM_UP: usize = 256;
        const BLOCKS: usize = 2048;
        const SWAP_EVERY: usize = 7;
        let az: Vec<f32> = (0..BUSES).map(|i| -180.0 + 30.0 * i as f32).collect();
        let positions: Vec<[f64; 3]> = az
            .iter()
            .map(|a| {
                let r = (-a).to_radians() as f64;
                [r.sin(), r.cos(), 0.0]
            })
            .collect();
        let mut direct = vec![ChannelFeed::Spatialized; BUSES];
        direct[BUSES - 1] = ChannelFeed::Lfe;
        let bus = noise(16 * BUSES * BRIR_BLOCK, 1);

        struct Case {
            label: String,
            stage: BrirStage,
            /// Two banks of the same orientation to swap between.
            banks: [Arc<KernelBank>; 2],
            /// `[at rest, turning]` → per round (mean, worst), microseconds.
            rounds: [Vec<(f64, f64)>; 2],
        }
        let mib = |bytes: usize| bytes as f64 / (1024.0 * 1024.0);
        let mut cases = Vec::new();
        for taps in [12_000usize, 24_000, 48_000, 96_000] {
            let set = synth_set_decay(&az, &[0.0], taps, taps as f32 / 4.0);
            for (name, ladder) in [("uniform", &UNIFORM[..]), ("ladder", &BRIR_LADDER[..])] {
                let stage = stage_on(ladder, &set, &positions, &direct);
                let banks = [0, 1].map(|_| Arc::new(build_bank(&stage.plan, &set, 0)));
                let levels = stage.plan.levels_for(set.max_taps());
                let partitions: Vec<usize> = (0..levels)
                    .map(|l| stage.plan.partitions_for(l, levels, set.max_taps()))
                    .collect();
                let bank_bytes: usize = banks[0]
                    .kernels
                    .iter()
                    .flatten()
                    .map(NonUniformKernel::bytes)
                    .sum();
                let stream_bytes = stage.streams.tails.bytes()
                    + stage
                        .streams
                        .inputs
                        .iter()
                        .map(crate::partitioned_conv::nonuniform::history_bytes)
                        .sum::<usize>();
                cases.push(Case {
                    label: format!(
                        "{:.2} s {name:7} {:16} bank {:4.1} MiB, streams {:4.1} MiB",
                        set.max_taps() as f64 / 48_000.0,
                        format!("{partitions:?}"),
                        mib(bank_bytes),
                        mib(stream_bytes)
                    ),
                    stage,
                    banks,
                    rounds: [Vec::new(), Vec::new()],
                });
            }
        }

        let mut out = vec![0.0f32; 2 * BRIR_BLOCK];
        for _ in 0..ROUNDS {
            for case in &mut cases {
                for (turning, rounds) in case.rounds.iter_mut().enumerate() {
                    let (mut total, mut worst) = (0.0f64, 0.0f64);
                    // The blocks before `WARM_UP` bring the case back into
                    // the cache the others pushed it out of.
                    for block in 0..WARM_UP + BLOCKS {
                        if turning == 1 && block % SWAP_EVERY == 0 {
                            let bank = &case.banks[block / SWAP_EVERY % 2];
                            case.stage.landed.bank = Some(Arc::clone(bank));
                        }
                        let frame = &bus[block % 16 * BUSES * BRIR_BLOCK..][..BUSES * BRIR_BLOCK];
                        let start = std::time::Instant::now();
                        case.stage.render_frame(
                            frame,
                            BUSES,
                            BRIR_BLOCK,
                            HeadPose::identity(),
                            &mut out,
                        );
                        let us = start.elapsed().as_secs_f64() * 1e6;
                        if block >= WARM_UP {
                            total += us;
                            worst = worst.max(us);
                        }
                    }
                    rounds.push((total / BLOCKS as f64, worst));
                }
            }
        }
        println!(
            "BRIR block times, µs per {BRIR_BLOCK}-sample block ({:.0} µs of audio), best of {ROUNDS} rounds",
            BRIR_BLOCK as f64 * 1e6 / 48_000.0
        );
        for case in &cases {
            let best = |rounds: &[(f64, f64)]| {
                rounds.iter().fold((f64::INFINITY, f64::INFINITY), |b, r| {
                    (b.0.min(r.0), b.1.min(r.1))
                })
            };
            let (rest, turning) = (best(&case.rounds[0]), best(&case.rounds[1]));
            println!(
                "{} | at rest: mean {:6.1} worst {:6.1} | turning: mean {:6.1} worst {:6.1}",
                case.label, rest.0, rest.1, turning.0, turning.1
            );
        }
    }

    #[cfg(not(feature = "sofa"))]
    #[test]
    fn a_load_without_sofa_support_reports_the_error() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<BrirStatus>::new()));
        let sink_seen = Arc::clone(&seen);
        let mut stage = BrirStage::with_status_sink(
            48000,
            Arc::new(move |s| sink_seen.lock().unwrap().push(s)),
        );
        stage.ensure_loaded(
            &"/nonexistent.sofa".into(),
            &BrirLoadOptions::default(),
            0,
            3,
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while seen.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let s = seen.lock().unwrap()[0].clone();
        assert_eq!(s.path, "/nonexistent.sofa");
        assert!(s.loaded.is_none());
        assert!(s.error.as_deref().unwrap_or("").contains("sofa"), "{s:?}");
        assert!(!stage.is_ready());
    }
}
