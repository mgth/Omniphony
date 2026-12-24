//! Rebuilds the render topology on the layout a headphone render pans onto
//! (a BRIR set's loudspeakers, or the editable layout), and on the grid a new
//! stream's bridge hints, when no host does it.
//!
//! [`RendererControl::render_layout_outdated`] says when that layout changed:
//! a set landed or went away, or the output switched between speakers and
//! headphones with one selected; [`RendererControl::bridge_grid_pending`],
//! when a stream's bridge hinted another grid (`crate::evaluation_grid`).
//! The OSC listener follows both and tells its clients
//! ([`RendererControl::relayout_by_host`]); a real-time host without one (the
//! CLI with OSC off, an embedded host) relies on this worker. An offline
//! render does it on the render thread instead (`settle_brir_layout`).
//!
//! The render thread only compares a fingerprint per frame and, when it
//! moved, asks; the build — a triangulation — runs here, on a background
//! thread. It publishes through the control: there is nothing to hand over
//! or to free, so this takes the queue of [`crate::stage_worker`] and not a
//! whole stage worker.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::evaluation_grid::GridDecision;
use crate::live_params::RendererControl;
use crate::stage_worker::{self, Sender};

/// How long the worker waits for a host's running rebuild before it looks
/// again.
const BUSY_RETRY: Duration = Duration::from_millis(50);

/// What a frame looks at: the layout fingerprint
/// ([`RendererControl::render_layout_fingerprint`]), the count of grid hints
/// offered, whether the output is binaural and whether the HRIR source is a
/// BRIR set.
type Seen = ((u64, u64, bool), u64, bool, bool);

pub(super) struct LayoutFollower {
    /// One slot: the worker rebuilds on whatever is wanted when it runs, so
    /// a request waiting there covers those that come after it.
    requests: Sender<()>,
    /// What the last frame looked at.
    last_seen: Option<Seen>,
}

impl LayoutFollower {
    pub(super) fn spawn(control: Arc<RendererControl>) -> Self {
        let requests = Sender::new(1, |mut rx| {
            stage_worker::spawn("render-layout-follower", move || {
                // Ends when the renderer, and its sender, is dropped.
                while rx.recv().is_some() {
                    follow(&control);
                }
            })
        });
        Self {
            requests,
            last_seen: None,
        }
    }

    /// Once per frame, from the render thread: ask the worker for a rebuild
    /// when what the layout depends on moved and the published topology is
    /// no longer for it, or a stream's bridge hinted another grid. Steady
    /// state is four atomic loads and a compare.
    pub(super) fn poll(&mut self, control: &RendererControl, binaural: bool, brir_source: bool) {
        let seen = (
            control.render_layout_fingerprint(),
            control.bridge_grids_offered(),
            binaural,
            brir_source,
        );
        if self.last_seen == Some(seen) {
            return;
        }
        self.last_seen = Some(seen);
        if !control.relayout_by_host()
            && (control.render_layout_outdated() || control.bridge_grid_pending())
        {
            // Full: a request is already pending, which covers this one.
            let _ = self.requests.send(());
        }
    }
}

/// Rebuild and publish the topology while it is outdated, or its grid no
/// longer the bridge's, and no host owns the rebuilds. Claims `recomputing`
/// like a host's recompute, so the two never publish over each other.
fn follow(control: &RendererControl) {
    // A rebuild a host queued behind this worker's (it found `recomputing`
    // held) is owed whatever it was for: run once more, unconditionally.
    let mut owed = false;
    loop {
        if !owed
            && (control.relayout_by_host()
                || (!control.render_layout_outdated() && !control.bridge_grid_pending()))
        {
            return;
        }
        if control
            .recomputing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            std::thread::sleep(BUSY_RETRY);
            continue;
        }
        // The debt is paid by this round; only a round overtaken again, or
        // a host queuing behind it, owes another.
        let mut rebuild = std::mem::take(&mut owed) || control.render_layout_outdated();
        // A new stream's grid: no rebuild when a topology on it is at hand
        // (`RendererControl::request_live_grid`).
        let mut grid_only = false;
        if control.bridge_grid_pending()
            && control.take_bridge_grid()
            && control.request_live_grid() == GridDecision::Rebuild
        {
            grid_only = !rebuild;
            rebuild = true;
        }
        if rebuild && let Some(plan) = control.prepare_topology_rebuild() {
            let current = control.active_topology();
            // A backend that panics is a failed build, as in a host's
            // recompute: the thread and `recomputing` must outlive it.
            let built = catch_unwind(AssertUnwindSafe(|| {
                plan.build_topology_reusing(Some(&current))
            }))
            .unwrap_or_else(|panic| {
                Err(anyhow::anyhow!(
                    "render backend panicked: {}",
                    stage_worker::panic_message(&*panic)
                ))
            });
            match built {
                Ok(topology) => {
                    if control.publish_topology_if_current(topology, grid_only.then_some(current)) {
                        log::info!(
                            "Render topology rebuilt on the {} layout",
                            if plan.brir_layout {
                                "BRIR set's"
                            } else {
                                "editable"
                            }
                        );
                    } else {
                        // A grid request overtook it: build again for that.
                        owed = true;
                    }
                }
                Err(e) => {
                    control.grid_rebuild_failed();
                    log::warn!("Render topology rebuild failed: {e}");
                }
            }
        }
        control.recomputing.store(false, Ordering::Release);
        control.bump_live_state();
        owed = control.recompute_pending.swap(false, Ordering::AcqRel) || owed;
        if !owed && !control.render_layout_outdated() && !control.bridge_grid_pending() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluation_grid::{EvaluationGrid, EvaluationGridSource};
    use crate::spatial_renderer::SpatialRenderer;
    use crate::speaker_layout::SpeakerLayout;
    use crate::test_support;
    use bridge_api::{RVbapCartesianDefaults, RVbapTableMode};

    fn hint(x: u32) -> EvaluationGrid {
        EvaluationGrid::from_hint(
            RVbapCartesianDefaults {
                x_size: x,
                y_size: 5,
                z_size: 3,
                z_neg_size: 3,
                allow_negative_z: false,
            },
            RVbapTableMode::Cartesian,
        )
    }

    /// A rebuild a host queued while the worker held `recomputing` is run
    /// once, then the worker goes back to rest: the debt does not outlive
    /// the round that pays it.
    #[test]
    fn a_queued_rebuild_runs_once_and_the_worker_returns() {
        let layout = SpeakerLayout::preset("7.1.4").expect("7.1.4 preset");
        let mut r = SpatialRenderer::new(test_support::small_grid_spec(layout)).expect("renderer");
        let control = r.renderer_control();
        control.seed_bridge_grid(hint(5));
        {
            let mut live = control.live.write();
            live.evaluation.source = EvaluationGridSource::Bridge;
            hint(5).apply(&mut live);
        }
        control.set_relayout_by_host(false);
        r.prepare_speaker_stage().expect("bands");

        assert!(control.offer_bridge_grid(hint(7)));
        control.recompute_pending.store(true, Ordering::Release);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = Arc::clone(&control);
        std::thread::spawn(move || {
            follow(&worker);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the follower returns once the queued rebuild ran");
        assert!(!control.bridge_grid_pending());
        assert!(!control.recompute_pending.load(Ordering::Acquire));
        assert_eq!(control.live.read().evaluation.cartesian.x_size, 7);
    }

    struct Panics;

    impl crate::plugin::PluginFactory for Panics {
        fn id(&self) -> &'static str {
            "panics"
        }
    }

    impl crate::backend_registry::BackendFactory for Panics {
        fn build_plan(
            &self,
            _ctx: &crate::backend_registry::BackendBuildCtx<'_>,
        ) -> Option<crate::backend_registry::BackendBuildPlan> {
            Some(crate::backend_registry::BackendBuildPlan::Dynamic(
                crate::backend_registry::DynamicBackendPlan::new("panics", || panic!("a bug")),
            ))
        }
    }

    /// A backend that panics fails that rebuild alone: the topology in force
    /// stays, `recomputing` is released for the host's rebuilds, and the next
    /// request is served.
    #[test]
    fn a_panicking_backend_fails_one_rebuild() {
        let layout = SpeakerLayout::preset("7.1.4").expect("7.1.4 preset");
        let r = SpatialRenderer::new(test_support::small_grid_spec(layout)).expect("renderer");
        let control = r.renderer_control();
        control.seed_bridge_grid(hint(5));
        {
            let mut live = control.live.write();
            live.evaluation.source = EvaluationGridSource::Bridge;
            hint(5).apply(&mut live);
        }
        control.set_relayout_by_host(false);
        control.register_backend(Box::new(Panics));
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            // The worker is in the idle class: a busy machine can leave it
            // without a core for seconds on end.
            let deadline = std::time::Instant::now() + Duration::from_secs(600);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let at_rest =
            || !control.bridge_grid_pending() && !control.recomputing.load(Ordering::Acquire);
        let mut follower = LayoutFollower::spawn(Arc::clone(&control));
        follower.poll(&control, false, false);
        wait("the first look", &at_rest);

        let before = control.active_topology();
        let backend = std::mem::replace(&mut control.live.write().backend_id, "panics".into());
        control.bump_geometry_generation();
        assert!(control.offer_bridge_grid(hint(7)));
        follower.poll(&control, false, false);
        wait("released after the panic", &at_rest);
        assert!(Arc::ptr_eq(&before, &control.active_topology()));

        control.live.write().backend_id = backend;
        assert!(control.offer_bridge_grid(hint(9)));
        follower.poll(&control, false, false);
        wait("the next request", &|| {
            !Arc::ptr_eq(&before, &control.active_topology())
        });
        wait("at rest", &at_rest);
    }
}
