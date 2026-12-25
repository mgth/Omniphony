//! What [`StageWorker`] promises the audio thread, whatever its two threads
//! are doing: no call allocates or frees, the latest request wins, and a
//! build that fails, panics or outlives the stage hurts nobody. Its own test
//! binary, for the counting allocator.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use renderer::backend_conformance::{CountingAllocator, count_heap_events};
use renderer::managed_files::StoreRoot;
use renderer::stage_worker::{
    REQUEST_CAPACITY, RETIRE_CAPACITY, RETIRE_RESERVE, StageBuilder, StageWorker, StatusSink,
};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// How long anything here may take before the test gives up on it. Only a
/// hang reaches it: the threads waited for are in the idle scheduling class,
/// and a busy machine can leave them without a core for seconds on end.
const HANG_GUARD: Duration = Duration::from_secs(600);

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let since = Instant::now();
    while !done() {
        assert!(since.elapsed() < HANG_GUARD, "still waiting: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A door a background thread waits at while it is shut.
#[derive(Default)]
struct Gate {
    shut: Mutex<bool>,
    moved: Condvar,
    /// Threads that have reached the door, shut or not.
    arrivals: AtomicUsize,
}

impl Gate {
    fn set_shut(&self, shut: bool) {
        *self.shut.lock().unwrap() = shut;
        self.moved.notify_all();
    }

    fn pass(&self) {
        self.arrivals.fetch_add(1, Ordering::AcqRel);
        let shut = self.shut.lock().unwrap();
        let (_open, wait) = self
            .moved
            .wait_timeout_while(shut, HANG_GUARD, |shut| *shut)
            .unwrap();
        assert!(!wait.timed_out(), "a gate left shut");
    }

    fn arrivals(&self) -> usize {
        self.arrivals.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Request {
    Build(usize),
    Fail,
    Panic,
}

/// What the tests see of the background threads.
#[derive(Default)]
struct Seen {
    /// Every build passes it.
    building: Gate,
    /// Every value the reclaimer frees passes it.
    freeing: Gate,
    /// The requests built, in order.
    built: Mutex<Vec<Request>>,
    /// Values freed on the thread named as the reclaimer or as the worker.
    freed_by_reclaimer: AtomicUsize,
    freed_by_worker: AtomicUsize,
    /// Set when the builder itself is dropped: both holders let go of it.
    builder_dropped: AtomicBool,
}

/// A build outcome that owns heap memory and says where it is freed.
struct Value {
    id: usize,
    _heap: Vec<u8>,
    seen: Arc<Seen>,
}

impl Value {
    fn new(id: usize, seen: &Arc<Seen>) -> Self {
        Self {
            id,
            _heap: vec![0; 64],
            seen: Arc::clone(seen),
        }
    }
}

impl Drop for Value {
    fn drop(&mut self) {
        match std::thread::current().name() {
            Some(Builder::RECLAIMER_NAME) => {
                self.seen.freeing.pass();
                self.seen.freed_by_reclaimer.fetch_add(1, Ordering::AcqRel);
            }
            Some(Builder::WORKER_NAME) => {
                self.seen.freed_by_worker.fetch_add(1, Ordering::AcqRel);
            }
            _ => {}
        }
    }
}

struct Builder {
    seen: Arc<Seen>,
}

impl Drop for Builder {
    fn drop(&mut self) {
        self.seen.builder_dropped.store(true, Ordering::Release);
    }
}

impl StageBuilder for Builder {
    const WORKER_NAME: &'static str = "test-stage-worker";
    const RECLAIMER_NAME: &'static str = "test-stage-reclaim";
    type Request = Request;
    /// The request, and the directory its stores are under.
    type Status = (Request, Option<std::path::PathBuf>);
    type Output = Value;
    type Retired = Box<Value>;

    fn build(
        &self,
        request: Request,
        stores: &StoreRoot,
        sink: &StatusSink<Self::Status>,
    ) -> Option<Value> {
        self.seen.building.pass();
        self.seen.built.lock().unwrap().push(request);
        sink((request, stores.dir()));
        match request {
            Request::Build(id) => Some(Value::new(id, &self.seen)),
            Request::Fail => None,
            Request::Panic => panic!("a build that panics, on purpose"),
        }
    }
}

fn worker() -> (StageWorker<Builder>, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let builder = Builder {
        seen: Arc::clone(&seen),
    };
    (
        StageWorker::with_status_sink(builder, Arc::new(|_| {})),
        seen,
    )
}

/// Take the outcome as an audio thread does: polling, off the heap.
fn take(worker: &StageWorker<Builder>) -> Box<Value> {
    let since = Instant::now();
    loop {
        let (taken, allocs, frees) = count_heap_events(|| worker.take());
        assert_eq!((allocs, frees), (0, 0), "taking a build");
        if let Some(value) = taken {
            return value;
        }
        assert!(since.elapsed() < HANG_GUARD, "no build came");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Request, take, retire, enough times to go around both queues: the round trip of a set swap
/// never touches the heap, and everything retired is freed by the reclaimer.
#[test]
fn a_swap_never_touches_the_heap_of_the_audio_thread() {
    let (vec, allocs, _) = count_heap_events(|| vec![0u8; 16]);
    assert_eq!(allocs, 1, "the counting allocator is the global one");
    drop(vec);
    let (mut worker, seen) = worker();
    const SWAPS: usize = 2 * RETIRE_CAPACITY + 7;
    for id in 0..SWAPS {
        let (sent, allocs, frees) = count_heap_events(|| worker.request(|| Request::Build(id)));
        assert!(sent);
        assert_eq!((allocs, frees), (0, 0), "request {id}");
        let value = take(&worker);
        assert_eq!(value.id, id);
        wait_for("room for a retirement", || worker.has_room());
        let ((), allocs, frees) = count_heap_events(|| worker.retire(value));
        assert_eq!((allocs, frees), (0, 0), "retirement {id}");
    }
    wait_for("the reclaimer", || {
        seen.freed_by_reclaimer.load(Ordering::Acquire) == SWAPS
    });
    assert_eq!(worker.leaked(), 0);
}

/// Requests in quick succession while a build runs: those the queue takes
/// are superseded by the last of them, one it cannot take is refused without
/// being made, and is accepted once the worker has caught up. An outcome
/// nobody took is freed by the worker, not by the audio thread.
#[test]
fn the_latest_request_wins_and_a_full_queue_refuses_without_side_effects() {
    let (mut worker, seen) = worker();
    seen.building.set_shut(true);
    assert!(worker.request(|| Request::Build(0)));
    wait_for("the first build", || seen.building.arrivals() == 1);
    let ((), allocs, frees) = count_heap_events(|| {
        for id in 1..=REQUEST_CAPACITY {
            assert!(worker.request(|| Request::Build(id)), "request {id}");
        }
        for _ in 0..1000 {
            let refused = !worker.request(|| unreachable!("made for a full queue"));
            assert!(refused);
        }
    });
    assert_eq!((allocs, frees), (0, 0));
    seen.building.set_shut(false);
    // The build that ran, then the last request alone; the first outcome,
    // not taken, is superseded.
    wait_for("the superseded outcome", || {
        seen.freed_by_worker.load(Ordering::Acquire) == 1
    });
    assert_eq!(take(&worker).id, REQUEST_CAPACITY);
    assert_eq!(
        *seen.built.lock().unwrap(),
        [Request::Build(0), Request::Build(REQUEST_CAPACITY)]
    );
    assert!(worker.request(|| Request::Build(99)), "room again");
    assert_eq!(take(&worker).id, 99);
}

/// Requests that never stop coming do not put a build off for ever: the
/// worker builds after a queue's worth of them, with more still waiting.
#[test]
fn requests_that_never_stop_do_not_hold_a_build_back() {
    #[derive(Default)]
    struct Feed {
        building: Gate,
        /// The last request queued.
        sent: AtomicUsize,
        stopped: AtomicBool,
        built: Mutex<Vec<usize>>,
    }
    struct Fed(usize, Arc<Feed>);
    struct Builds;
    impl StageBuilder for Builds {
        const WORKER_NAME: &'static str = "test-fed-worker";
        const RECLAIMER_NAME: &'static str = "test-fed-reclaim";
        type Request = Fed;
        type Status = ();
        type Output = ();
        type Retired = ();
        fn build(&self, Fed(id, feed): Fed, _: &StoreRoot, _: &StatusSink<()>) -> Option<()> {
            feed.building.pass();
            feed.built.lock().unwrap().push(id);
            None
        }
        /// Returns once another request is queued: the worker never finds
        /// the queue empty.
        fn coalesce(_: Fed, newer: Fed) -> Fed {
            wait_for("the next request", || {
                newer.1.sent.load(Ordering::Acquire) > newer.0
                    || newer.1.stopped.load(Ordering::Acquire)
            });
            newer
        }
    }
    let feed = Arc::new(Feed::default());
    let mut worker = StageWorker::with_status_sink(Builds, Arc::new(|()| {}));
    let mut send = |id: usize| {
        let sent = worker.request(|| Fed(id, Arc::clone(&feed)));
        if sent {
            feed.sent.store(id, Ordering::Release);
        }
        sent
    };
    // Held on a first build until the queue is full.
    feed.building.set_shut(true);
    assert!(send(0));
    wait_for("the first build", || feed.building.arrivals() == 1);
    let mut next = 1;
    while send(next) {
        next += 1;
    }
    assert_eq!(next, REQUEST_CAPACITY + 1);
    feed.building.set_shut(false);
    wait_for("a build", || {
        while send(next) {
            next += 1;
        }
        let built = feed.built.lock().unwrap().len();
        // Before any panic, which would leave the worker waiting.
        let endless = next > 4 * REQUEST_CAPACITY;
        if built >= 2 || endless {
            feed.stopped.store(true, Ordering::Release);
        }
        assert!(!endless || built >= 2, "the worker only merges");
        built >= 2
    });
    assert_eq!(feed.built.lock().unwrap()[..2], [0, REQUEST_CAPACITY]);
}

/// The reclaimer stuck freeing one value: retirements queue up, the worker
/// says when a stage must stop taking builds, and what a stage retires past
/// the queue all the same is leaked and counted, never freed here.
#[test]
fn a_full_retire_queue_leaks_rather_than_free_on_the_audio_thread() {
    const EXCESS: usize = 10;
    let (mut worker, seen) = worker();
    let mut values = (0..1 + RETIRE_CAPACITY + EXCESS)
        .map(|id| Box::new(Value::new(id, &seen)))
        .collect::<Vec<_>>()
        .into_iter();
    seen.freeing.set_shut(true);
    worker.retire(values.next().unwrap());
    // Popped from the queue, and held.
    wait_for("the reclaimer", || seen.freeing.arrivals() == 1);
    let ((), allocs, frees) = count_heap_events(|| {
        for queued in 0..RETIRE_CAPACITY {
            assert_eq!(
                worker.has_room(),
                queued + RETIRE_RESERVE <= RETIRE_CAPACITY,
                "with {queued} queued"
            );
            worker.retire(values.next().unwrap());
        }
        assert_eq!(worker.leaked(), 0);
        for value in values.by_ref() {
            worker.retire(value);
        }
    });
    assert_eq!((allocs, frees), (0, 0), "with the reclaimer stuck");
    assert_eq!(worker.leaked(), EXCESS as u64);
    seen.freeing.set_shut(false);
    wait_for("the queue", || {
        seen.freed_by_reclaimer.load(Ordering::Acquire) == 1 + RETIRE_CAPACITY
    });
    assert!(worker.has_room());
}

/// A build that fails or panics hands nothing over, leaves an outcome that
/// waits in the slot where it is, and the worker serves the next request.
#[test]
fn a_failed_or_panicking_build_leaves_the_worker_running() {
    let (mut worker, seen) = worker();
    for (round, broken) in [Request::Fail, Request::Panic, Request::Panic]
        .into_iter()
        .enumerate()
    {
        let built = || seen.built.lock().unwrap().len();
        let before = built();
        assert!(worker.request(|| broken));
        wait_for("the broken build", || built() == before + 1);
        assert!(worker.request(|| Request::Build(round)));
        assert_eq!(take(&worker).id, round, "after {broken:?}");
        assert!(worker.take().is_none(), "one outcome per build");
    }
    // An outcome nobody has taken yet when a build breaks: the second broken
    // build starts once the worker is done with the first.
    for request in [
        Request::Build(7),
        Request::Fail,
        Request::Panic,
        Request::Fail,
    ] {
        let built = || seen.built.lock().unwrap().len();
        let before = built();
        assert!(worker.request(|| request));
        wait_for("each build in turn", || built() == before + 1);
    }
    assert_eq!(worker.take().expect("still there").id, 7);
}

/// A request, an outcome and a retired value whose destructors panic, as a
/// contributed backend's may, cost neither thread anything: the request made
/// after them is built and handed over.
#[test]
fn a_destructor_that_panics_costs_no_request() {
    struct Bomb(usize);
    impl Drop for Bomb {
        fn drop(&mut self) {
            assert!(self.0 == 0, "a destructor that panics, on purpose");
        }
    }
    struct Bombs(Arc<Gate>);
    impl StageBuilder for Bombs {
        const WORKER_NAME: &'static str = "test-bomb-worker";
        const RECLAIMER_NAME: &'static str = "test-bomb-reclaim";
        type Request = Bomb;
        type Status = ();
        type Output = Bomb;
        type Retired = Box<Bomb>;
        fn build(&self, mut request: Bomb, _: &StoreRoot, _: &StatusSink<()>) -> Option<Bomb> {
            self.0.pass();
            Some(Bomb(std::mem::take(&mut request.0)))
        }
    }
    let gate = Arc::new(Gate::default());
    let mut worker = StageWorker::with_status_sink(Bombs(Arc::clone(&gate)), Arc::new(|()| {}));
    for round in 0..3 {
        // Held on a first build, with requests queued behind it: they are
        // coalesced, then what they make replaces the first outcome.
        gate.set_shut(true);
        let arrivals = gate.arrivals();
        assert!(worker.request(|| Bomb(1)));
        wait_for("the worker at the gate", || gate.arrivals() > arrivals);
        for id in 2..5 {
            assert!(worker.request(|| Bomb(10 * round + id)));
        }
        gate.set_shut(false);
        wait_for("both builds", || gate.arrivals() == arrivals + 2);
        // The first outcome, unless the last one has replaced it, then the
        // last: none is dropped here.
        let mut taken = 0;
        wait_for("the last request", || {
            if let Some(bomb) = worker.take() {
                taken = bomb.0;
                worker.retire(bomb);
            }
            taken == 10 * round + 4
        });
    }
}

/// Dropped in the middle of a build, with requests queued and values
/// retired: the drop waits for neither thread, and both end once they have
/// built the latest request and freed everything.
#[test]
fn dropping_the_worker_during_a_build_waits_for_nothing_and_ends_the_threads() {
    let (mut worker, seen) = worker();
    seen.building.set_shut(true);
    seen.freeing.set_shut(true);
    assert!(worker.request(|| Request::Build(0)));
    wait_for("the build", || seen.building.arrivals() == 1);
    assert!(worker.request(|| Request::Build(1)));
    assert!(worker.request(|| Request::Build(2)));
    for id in 10..13 {
        worker.retire(Box::new(Value::new(id, &seen)));
    }
    // Returns although both gates are shut: a drop that waited for a thread
    // would end in the gate's own timeout.
    drop(worker);
    assert!(seen.built.lock().unwrap().is_empty());
    assert!(!seen.builder_dropped.load(Ordering::Acquire));
    seen.building.set_shut(false);
    seen.freeing.set_shut(false);
    wait_for("the worker's end", || {
        seen.builder_dropped.load(Ordering::Acquire)
    });
    assert_eq!(
        *seen.built.lock().unwrap(),
        [Request::Build(0), Request::Build(2)]
    );
    // Every outcome and every retirement is freed, and nothing holds on to
    // the threads' state: they are gone.
    wait_for("the threads' end", || Arc::strong_count(&seen) == 1);
    assert_eq!(seen.freed_by_reclaimer.load(Ordering::Acquire), 3);
    assert_eq!(seen.freed_by_worker.load(Ordering::Acquire), 2);
}

/// Synchronous builds run on the caller, report there, and are there to take
/// at once; the stores set last are the ones a build looks names up in,
/// on either path.
#[test]
fn synchronous_builds_land_at_once_and_stores_reach_both_paths() {
    let seen = Arc::new(Seen::default());
    let reports = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&reports);
    let mut worker = StageWorker::with_status_sink(
        Builder {
            seen: Arc::clone(&seen),
        },
        Arc::new(move |(_, dir)| {
            let thread = std::thread::current().id();
            sink.lock().unwrap().push((dir, thread));
        }),
    );
    let root = std::env::temp_dir().join("orender-stage-worker-stores");
    let config = Some(root.join("config.yaml"));
    worker.set_stores(StoreRoot::following(Arc::new(parking_lot::Mutex::new(
        config,
    ))));
    worker.set_synchronous_builds(true);
    for id in 0..3 {
        assert!(worker.request(|| Request::Build(id)));
        assert_eq!(worker.take().expect("built here").id, id);
    }
    assert!(worker.request(|| Request::Fail));
    assert!(worker.take().is_none());
    worker.set_synchronous_builds(false);
    assert!(worker.request(|| Request::Build(3)));
    assert_eq!(take(&worker).id, 3);
    let reports = reports.lock().unwrap();
    assert_eq!(reports.len(), 5);
    let here = std::thread::current().id();
    for (i, (dir, thread)) in reports.iter().enumerate() {
        assert_eq!(dir.as_ref(), Some(&root), "report {i}");
        assert_eq!(*thread == here, i < 4, "report {i}");
    }
}

/// A build of the worker's that lands between a synchronous one and its
/// taking does not replace it: the stage takes the one made here first, then
/// the late one, which it can tell is not the one it wants.
#[test]
fn a_late_worker_build_does_not_replace_a_synchronous_one() {
    let (mut worker, seen) = worker();
    seen.building.set_shut(true);
    assert!(worker.request(|| Request::Build(1)));
    wait_for("the worker's build", || seen.building.arrivals() == 1);
    seen.building.set_shut(false);
    worker.set_synchronous_builds(true);
    assert!(worker.request(|| Request::Build(2)));
    worker.set_synchronous_builds(false);
    // Built after the first one: that one is in the slot by then.
    assert!(worker.request(|| Request::Fail));
    wait_for("the worker", || {
        seen.built.lock().unwrap().contains(&Request::Fail)
    });
    assert_eq!(worker.take().expect("built here").id, 2);
    assert_eq!(worker.take().expect("the worker's").id, 1);
    assert!(worker.take().is_none());
}

/// A stage may join requests queued together, and an outcome nobody has
/// taken with the next one: each is handed the older first, on the worker as
/// for synchronous builds.
#[test]
fn a_stage_may_join_queued_requests_and_waiting_outcomes() {
    struct Joins(Arc<Seen>);
    fn join(mut older: Vec<usize>, newer: Vec<usize>) -> Vec<usize> {
        older.extend(newer);
        older
    }
    impl StageBuilder for Joins {
        const WORKER_NAME: &'static str = "test-join-worker";
        const RECLAIMER_NAME: &'static str = "test-join-reclaim";
        type Request = Vec<usize>;
        type Status = ();
        type Output = Vec<usize>;
        type Retired = ();
        fn build(
            &self,
            mut request: Vec<usize>,
            _: &StoreRoot,
            _: &StatusSink<()>,
        ) -> Option<Vec<usize>> {
            self.0.building.pass();
            // Marks what was built in one go.
            request.push(100);
            Some(request)
        }
        fn coalesce(older: Vec<usize>, newer: Vec<usize>) -> Vec<usize> {
            join(older, newer)
        }
        fn merge(waiting: Vec<usize>, newer: Vec<usize>) -> Vec<usize> {
            join(waiting, newer)
        }
    }
    let seen = Arc::new(Seen::default());
    let mut worker = StageWorker::with_status_sink(Joins(Arc::clone(&seen)), Arc::new(|_| {}));
    seen.building.set_shut(true);
    assert!(worker.request(|| vec![0]));
    wait_for("the first build", || seen.building.arrivals() == 1);
    for id in 1..4 {
        assert!(worker.request(|| vec![id]));
    }
    seen.building.set_shut(false);
    wait_for("the second build", || seen.building.arrivals() == 2);
    // A third one starts once the second has been handed over.
    assert!(worker.request(|| vec![4]));
    wait_for("the third build", || seen.building.arrivals() == 3);
    // Not on the first look if the third is being joined to them just now.
    let mut taken = None;
    wait_for("two outcomes, joined", || {
        taken = worker.take();
        taken.is_some()
    });
    let taken = taken.expect("waited for");
    assert!(
        taken.starts_with(&[0, 100, 1, 2, 3, 100]),
        "older first: {taken:?}"
    );

    let mut worker = StageWorker::with_status_sink(Joins(seen), Arc::new(|_| {}));
    worker.set_synchronous_builds(true);
    assert!(worker.request(|| vec![5]));
    assert!(worker.request(|| vec![6]));
    assert_eq!(*worker.take().expect("built here"), [5, 100, 6, 100]);
}

/// Both threads stay in the idle scheduling class.
#[cfg(target_os = "linux")]
#[test]
fn both_threads_run_in_the_idle_class() {
    struct Policies;
    struct ReportsOnDrop(Arc<AtomicUsize>);
    fn policy() -> usize {
        // SAFETY: pid 0 is the calling thread.
        unsafe { libc::sched_getscheduler(0) as usize }
    }
    impl Drop for ReportsOnDrop {
        fn drop(&mut self) {
            self.0.store(policy(), Ordering::Release);
        }
    }
    impl StageBuilder for Policies {
        const WORKER_NAME: &'static str = "test-policy-worker";
        const RECLAIMER_NAME: &'static str = "test-policy-reclaim";
        type Request = ();
        type Status = ();
        type Output = usize;
        type Retired = ReportsOnDrop;
        fn build(&self, _: (), _: &StoreRoot, _: &StatusSink<()>) -> Option<usize> {
            Some(policy())
        }
    }
    let mut worker = StageWorker::with_status_sink(Policies, Arc::new(|_| {}));
    let reclaimer = Arc::new(AtomicUsize::new(usize::MAX));
    worker.retire(ReportsOnDrop(Arc::clone(&reclaimer)));
    assert!(worker.request(|| ()));
    let built = Mutex::new(None);
    wait_for("the build", || {
        let mut built = built.lock().unwrap();
        *built = built.take().or_else(|| worker.take());
        built.is_some()
    });
    assert_eq!(
        built.into_inner().unwrap().as_deref(),
        Some(&(libc::SCHED_IDLE as usize))
    );
    wait_for("the reclaimer", || {
        reclaimer.load(Ordering::Acquire) != usize::MAX
    });
    assert_eq!(reclaimer.load(Ordering::Acquire), libc::SCHED_IDLE as usize);
}
