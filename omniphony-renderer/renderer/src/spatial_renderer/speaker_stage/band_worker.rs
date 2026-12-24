//! Builds the speaker stage's band engines off the render thread.
//!
//! A band set — one engine per crossover band, each with its own gain table,
//! plus the crossover bank and the unified table — takes from milliseconds to
//! seconds to build. The render thread asks the worker for the set a topology
//! needs and keeps rendering the one it has until the new one lands, the way
//! the other stages hand over their builds ([`crate::stage_worker`]).
//!
//! A build that fails, or panics in a backend, is handed back as a
//! [`FailedBuild`]: the render thread stops waiting for that set, the reason
//! goes to the log and to the control (for the clients), and the worker
//! carries on with the next request.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

use super::{BandSet, BandSetKey, PreviousBands, SpeakerRenderStage};
use crate::live_params::{RenderTopology, RendererControl};
use crate::managed_files::StoreRoot;
use crate::spatial_renderer::components::BandRenderer;
use crate::stage_worker::{StageBuilder, StageWorker, StatusSink, discard};

pub(super) type BandWorker = StageWorker<BandBuilder>;

/// Start the worker of a stage of `num_speakers` channels.
pub(super) fn spawn(
    control: Arc<RendererControl>,
    num_speakers: usize,
    sample_rate: u32,
) -> BandWorker {
    let builder = BandBuilder::new(control, num_speakers, sample_rate);
    // Its failures go to the control, with the reason: no status to report.
    StageWorker::with_status_sink(builder, Arc::new(|()| {}))
}

/// The set to build.
pub(super) struct BandRequest {
    pub(super) topology: Arc<RenderTopology>,
    pub(super) key: BandSetKey,
    /// The channels to allocate crossover filter memory for.
    pub(super) filtered_channels: Range<usize>,
}

/// What the worker hands back for the request it built: the set, to install
/// if it is still the one wanted, or no set.
pub(super) type BandOutcome = Result<BandSet, FailedBuild>;

/// A key the worker could not build a set for. Carries the topology, so the
/// address in the key cannot be reused while the stage remembers the failure.
#[derive(Clone)]
pub(super) struct FailedBuild {
    pub(super) key: BandSetKey,
    /// Held, never read: what keeps the address `key` names from being reused.
    #[allow(dead_code)]
    pub(super) topology: Arc<RenderTopology>,
}

/// What the render thread is done with. What a variant holds is only ever
/// dropped, by the reclaimer.
#[allow(dead_code)]
pub(super) enum Retired {
    /// An outcome not wanted, or an installed one with the buffers it
    /// replaced, in the box it came in.
    Outcome(Box<BandOutcome>),
    /// A failure the stage remembered.
    Failure(FailedBuild),
}

/// The bands a build starts from: those of the last set built by the worker
/// or seeded by the render thread, and the topology they are for. A build for
/// that same topology shares them with the set it came from, so a set the
/// render thread drops keeps no table of its own alive here.
#[derive(Clone, Default)]
struct LastBands {
    topology: Option<Arc<RenderTopology>>,
    bands: Vec<BandRenderer>,
    /// Seeds so far: a build during which one came leaves it in place.
    seeds: u64,
}

pub(super) struct BandBuilder {
    control: Arc<RendererControl>,
    num_speakers: usize,
    sample_rate: u32,
    /// Locked to copy or replace the handles, never during a build. The
    /// render thread only locks it for a synchronous build.
    last: Mutex<LastBands>,
    /// Whether the clients were last told of a failed build: the next build
    /// that goes through takes the error back.
    error_reported: AtomicBool,
}

impl BandBuilder {
    pub(super) fn new(
        control: Arc<RendererControl>,
        num_speakers: usize,
        sample_rate: u32,
    ) -> Self {
        Self {
            control,
            num_speakers,
            sample_rate,
            last: Mutex::default(),
            error_reported: AtomicBool::new(false),
        }
    }

    /// The bands a synchronous build just made for `topology`, for the
    /// worker's next build to start from. They replace those of a build under
    /// way too: it was asked for before them.
    pub(super) fn seed(&self, topology: Arc<RenderTopology>, bands: Vec<BandRenderer>) {
        let mut last = self.last.lock();
        let seeded = LastBands {
            topology: Some(topology),
            bands,
            seeds: last.seeds + 1,
        };
        let replaced = std::mem::replace(&mut *last, seeded);
        drop(last);
        drop(replaced);
    }

    /// Remember the bands of a set built from `from`, unless some were seeded
    /// since. The bands let go of may be the last of a backend.
    fn remember(&self, from: LastBands, topology: &Arc<RenderTopology>, bands: &[BandRenderer]) {
        let built = LastBands {
            topology: Some(Arc::clone(topology)),
            bands: bands.to_vec(),
            seeds: from.seeds,
        };
        discard(from);
        let mut last = self.last.lock();
        let unused = if last.seeds == built.seeds {
            std::mem::replace(&mut *last, built)
        } else {
            built
        };
        drop(last);
        discard(unused);
    }
}

impl StageBuilder for BandBuilder {
    const WORKER_NAME: &'static str = "speaker-band-worker";
    const RECLAIMER_NAME: &'static str = "speaker-band-reclaimer";

    type Request = BandRequest;
    type Status = ();
    type Output = BandOutcome;
    type Retired = Retired;

    /// On the worker only: the stage makes its synchronous builds itself (see
    /// [`SpeakerRenderStage::refresh_for_topology`]).
    fn build(
        &self,
        request: BandRequest,
        _stores: &StoreRoot,
        _sink: &StatusSink<()>,
    ) -> Option<BandOutcome> {
        let BandRequest {
            topology,
            key,
            filtered_channels,
        } = request;
        let from = self.last.lock().clone();
        // A backend that panics is an error here, not a panic: the stage must
        // hear that there will be no set for this key.
        let built = SpeakerRenderStage::build_band_set(
            &self.control,
            Arc::clone(&topology),
            key,
            self.num_speakers,
            self.sample_rate,
            PreviousBands {
                topology: from.topology.as_ref(),
                bands: &from.bands,
            },
            filtered_channels,
        );
        Some(match built {
            Ok(set) => {
                self.remember(from, &topology, &set.render_bands);
                if self.error_reported.swap(false, Ordering::Relaxed) {
                    self.control.report_band_build_error(String::new());
                }
                Ok(set)
            }
            Err(e) => {
                let message = format!(
                    "Speaker stage: band engines not rebuilt ({e:#}); the previous ones keep rendering"
                );
                log::error!("{message}");
                self.control.report_band_build_error(message);
                self.error_reported.store(true, Ordering::Relaxed);
                discard(from);
                Err(FailedBuild { key, topology })
            }
        })
    }
}
