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
    /// One slot is enough: the worker rebuilds on whatever is wanted when it
    /// runs.
    requests: Sender<()>,
    /// A request found the slot full. It is sent again on the next frames:
    /// the worker may be taking the one that waits, and have looked at what
    /// is wanted just before it changed.
    refused: bool,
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
            refused: false,
            last_seen: None,
        }
    }

    /// Once per frame, from the render thread: ask the worker for a rebuild
    /// when what the layout depends on moved and the published topology is
    /// no longer for it, or a stream's bridge hinted another grid. Steady
    /// state is four atomic loads, a flag and a compare.
    pub(super) fn poll(&mut self, control: &RendererControl, binaural: bool, brir_source: bool) {
        if self.refused {
            self.request();
        }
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
            self.request();
        }
    }

    fn request(&mut self) {
        self.refused = self.requests.send(()).is_err();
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
        if rebuild {
            // A backend that panics, in its plan, its build or a destructor,
            // is a failed rebuild: the thread and the claim on `recomputing`
            // must outlive it.
            let published = catch_unwind(AssertUnwindSafe(|| rebuild_once(control, grid_only)))
                .unwrap_or_else(|panic| {
                    Err(anyhow::anyhow!(
                        "render backend panicked: {}",
                        stage_worker::panic_message(&*panic)
                    ))
                });
            match published {
                // Overtaken by a grid request: build again for that.
                Ok(published) => owed = !published,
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

/// Plan, build and publish one topology. `false` when a later grid request
/// overtook it; `true` when it is in force, or when there is none to plan.
fn rebuild_once(control: &RendererControl, grid_only: bool) -> anyhow::Result<bool> {
    let Some(plan) = control.prepare_topology_rebuild() else {
        return Ok(true);
    };
    let current = control.active_topology();
    let topology = plan.build_topology_reusing(Some(&current))?;
    let published = control.publish_topology_if_current(topology, grid_only.then_some(current));
    if published {
        log::info!(
            "Render topology rebuilt on the {} layout",
            if plan.brir_layout {
                "BRIR set's"
            } else {
                "editable"
            }
        );
    }
    Ok(published)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluation_grid::{EvaluationGrid, EvaluationGridSource};
    use crate::spatial_renderer::SpatialRenderer;
    use crate::speaker_layout::SpeakerLayout;
    use crate::test_support;
    use bridge_api::{RVbapCartesianDefaults, RVbapTableMode};
    use std::sync::atomic::AtomicUsize;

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

    /// A backend that panics, in its plan or in its build, and counts.
    struct Panics {
        in_plan: bool,
        panics: Arc<AtomicUsize>,
    }

    impl crate::plugin::PluginFactory for Panics {
        fn id(&self) -> &'static str {
            if self.in_plan {
                "panics_plan"
            } else {
                "panics_build"
            }
        }
    }

    impl crate::backend_registry::BackendFactory for Panics {
        fn build_plan(
            &self,
            _ctx: &crate::backend_registry::BackendBuildCtx<'_>,
        ) -> Option<crate::backend_registry::BackendBuildPlan> {
            let panics = Arc::clone(&self.panics);
            let bug = move || {
                panics.fetch_add(1, Ordering::AcqRel);
                panic!("a bug")
            };
            if self.in_plan {
                let _ = bug();
            }
            Some(crate::backend_registry::BackendBuildPlan::Dynamic(
                crate::backend_registry::DynamicBackendPlan::new("panics_build", bug),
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
        let panics = Arc::new(AtomicUsize::new(0));
        for in_plan in [true, false] {
            control.register_backend(Box::new(Panics {
                in_plan,
                panics: Arc::clone(&panics),
            }));
        }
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
        let ask = |follower: &mut LayoutFollower, backend: &str, x: u32| {
            control.live.write().backend_id = backend.into();
            control.bump_geometry_generation();
            assert!(control.offer_bridge_grid(hint(x)));
            follower.poll(&control, false, false);
        };
        let good = control.live.read().backend_id.clone();
        let mut grid = 5;
        for (round, broken) in ["panics_plan", "panics_build"].into_iter().enumerate() {
            let before = control.active_topology();
            ask(&mut follower, broken, grid + 2);
            wait("the panic", &|| panics.load(Ordering::Acquire) == round + 1);
            wait("released after the panic", &at_rest);
            assert!(Arc::ptr_eq(&before, &control.active_topology()));

            ask(&mut follower, &good, grid + 4);
            wait("the next request", &|| {
                !Arc::ptr_eq(&before, &control.active_topology())
            });
            wait("at rest", &at_rest);
            assert_eq!(panics.load(Ordering::Acquire), round + 1, "not tried again");
            grid += 4;
        }
    }

    /// A request that finds the slot full is sent again on a later frame,
    /// though nothing moved since.
    #[test]
    fn a_refused_request_is_sent_again() {
        let layout = SpeakerLayout::preset("7.1.4").expect("7.1.4 preset");
        let r = SpatialRenderer::new(test_support::small_grid_spec(layout)).expect("renderer");
        let control = r.renderer_control();
        control.set_relayout_by_host(false);
        let mut queue = None;
        let mut follower = LayoutFollower {
            requests: Sender::new(1, |rx| {
                queue = Some(rx);
                std::thread::current()
            }),
            refused: false,
            last_seen: None,
        };
        let mut queue = queue.expect("a queue");
        for x in [7, 9] {
            assert!(control.offer_bridge_grid(hint(x)));
            follower.poll(&control, false, false);
        }
        assert!(queue.try_recv().is_some() && queue.try_recv().is_none());
        follower.poll(&control, false, false);
        assert!(queue.try_recv().is_some(), "the second one");
        follower.poll(&control, false, false);
        assert!(queue.try_recv().is_none(), "once");
    }
}
