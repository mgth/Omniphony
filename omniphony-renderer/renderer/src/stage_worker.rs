//! The background half of a render stage: a thread that builds what the
//! stage plays, a slot the audio thread takes it from, and a thread that
//! frees what the audio thread replaces.
//!
//! A stage that convolves with data taking milliseconds to seconds to
//! prepare (files read, filters partitioned) describes the work as a
//! [`StageBuilder`] and holds a [`StageWorker`]. On the audio thread it then:
//!
//! 1. asks for a build when what it wants changes ([`StageWorker::request`]);
//! 2. takes the outcome when there is one ([`StageWorker::take`]) and checks
//!    it is still the one wanted;
//! 3. hands back everything it replaces ([`StageWorker::retire`]).
//!
//! # What the audio thread may rely on
//!
//! None of those calls allocates, frees, takes a lock or waits, whatever the
//! two threads are doing. The queues are single-producer rings whose slots
//! exist from the start, a slot is one atomic pointer, and waking a thread
//! is an unpark. (A bounded `std::sync::mpsc` channel does not allocate
//! either, but it takes a mutex to wake its receiver, which here is a thread
//! of the idle scheduling class: preempted while it holds that mutex, it
//! would hold the audio thread up.) Synchronous builds are the exception, by
//! design: see [`StageWorker::set_synchronous_builds`].
//!
//! # When a queue is full
//!
//! - **Requests** ([`REQUEST_CAPACITY`]): [`StageWorker::request`] makes and
//!   sends nothing and returns `false`; the stage asks again on its next
//!   frame. The worker builds the latest of the requests it finds (or what
//!   [`StageBuilder::coalesce`] makes of them), so nothing is lost. It
//!   merges at most a queue's worth into one build; what is still queued
//!   then is for the next one, which follows at once.
//! - **Retirements** ([`RETIRE_CAPACITY`]): a stage takes a new build only
//!   while [`StageWorker::has_room`] holds, which keeps [`RETIRE_RESERVE`]
//!   slots for what adopting it retires. With the reclaimer behind, the stage
//!   keeps playing what it has. Should a stage retire more than the reserve
//!   all the same, what does not fit is leaked rather than freed on the audio
//!   thread, and counted ([`StageWorker::leaked`]); the reclaimer logs it.
//!   With synchronous builds it is freed on the spot: that caller may free,
//!   and a stage may then go on without room
//!   ([`StageWorker::builds_synchronously`]).
//!
//! # Failures and the end
//!
//! A build that fails returns `None`; one that panics is caught and logged.
//! Either way nothing reaches the slot, the stage keeps what it plays, and
//! the worker serves the next request. Dropping the [`StageWorker`] waits for
//! neither thread: the worker ends after the build it is on and the latest
//! request still queued, the reclaimer once it has freed what was retired.

use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::thread::Thread;

use crate::managed_files::StoreRoot;

/// Requests queued for the worker. All those queued during a build make one
/// build, so this is how many changes may come during a build (a slider
/// dragged, a head turning, while a file loads) before one is refused and
/// the last one queued gets built, and reported, on the way to it.
pub const REQUEST_CAPACITY: usize = 256;

/// Retirements queued for the reclaimer.
pub const RETIRE_CAPACITY: usize = 128;

/// Slots [`StageWorker::has_room`] keeps free in the reclaimer's queue: more
/// than a stage retires between taking a build and having left the path with
/// nothing taken in between (each stage says what that adds up to).
pub const RETIRE_RESERVE: usize = 16;

/// Where a stage reports the outcome of its builds: called on the worker, or
/// on the calling thread for a synchronous build.
pub type StatusSink<S> = Arc<dyn Fn(S) + Send + Sync>;

/// What a stage has built in the background.
pub trait StageBuilder: Send + Sync + 'static {
    /// Name of the thread that builds.
    const WORKER_NAME: &'static str;
    /// Name of the thread that frees.
    const RECLAIMER_NAME: &'static str;

    /// What to build. The audio thread makes it: it must be cheap to make
    /// and own nothing the audio thread would have to allocate.
    type Request: Send + 'static;
    /// What a build reports to the [`StatusSink`].
    type Status: 'static;
    /// What a build hands over.
    type Output: Send + 'static;
    /// What the audio thread hands back to be freed.
    type Retired: Send + 'static;

    /// Build what `request` asks for, looking bare file names up in `stores`,
    /// and report the outcome to `sink`. `None` when there is nothing to hand
    /// over: the stage keeps what it plays.
    fn build(
        &self,
        request: Self::Request,
        stores: &StoreRoot,
        sink: &StatusSink<Self::Status>,
    ) -> Option<Self::Output>;

    /// What to build of two requests queued one after the other: the newer
    /// one, unless the stage says otherwise. Looked up in the stores set when
    /// the newer one was made.
    fn coalesce(older: Self::Request, newer: Self::Request) -> Self::Request {
        discard(older);
        newer
    }

    /// What to leave for the stage when it has not taken `waiting` yet and
    /// `newer` has been built: the newer one, unless the stage says
    /// otherwise. What this drops is freed on the thread that builds.
    fn merge(waiting: Self::Output, newer: Self::Output) -> Self::Output {
        discard(waiting);
        newer
    }
}

/// A request with the stores set when it was made.
struct Job<R> {
    request: R,
    stores: StoreRoot,
}

/// See the module doc.
pub struct StageWorker<B: StageBuilder> {
    builder: Arc<B>,
    sink: StatusSink<B::Status>,
    stores: StoreRoot,
    synchronous_builds: bool,
    /// The worker's last outcome, until the stage takes it.
    ready: Arc<Slot<B::Output>>,
    /// The last synchronous build's: apart from the worker's, which would
    /// otherwise replace it when it lands before the stage takes this one.
    built_here: Slot<B::Output>,
    requests: Sender<Job<B::Request>>,
    retired: Sender<B::Retired>,
    /// Read by the reclaimer too, which logs what the audio thread cannot.
    leaked: Arc<AtomicU64>,
}

impl<B: StageBuilder> StageWorker<B> {
    /// Start `builder`'s threads, its builds reported to `sink`.
    pub fn with_status_sink(builder: B, sink: StatusSink<B::Status>) -> Self {
        let leaked = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&leaked);
        let mut worker = Self::with_reclaimer(builder, sink, |mut retired| {
            spawn(B::RECLAIMER_NAME, move || {
                let mut logged = 0;
                while let Some(retired) = retired.recv() {
                    discard(retired);
                    let leaked = seen.load(Ordering::Relaxed);
                    if leaked != logged {
                        logged = leaked;
                        log::error!(
                            "{}: {leaked} value(s) leaked, the queue was full",
                            B::RECLAIMER_NAME
                        );
                    }
                }
            })
        });
        worker.leaked = leaked;
        worker
    }

    /// [`Self::with_status_sink`] with the reclaimer `start` makes of the
    /// queue it is to drain (the tests stall it).
    pub(crate) fn with_reclaimer(
        builder: B,
        sink: StatusSink<B::Status>,
        start: impl FnOnce(Receiver<B::Retired>) -> Thread,
    ) -> Self {
        let builder = Arc::new(builder);
        let ready = Arc::new(Slot::empty());
        let requests = {
            let builder = Arc::clone(&builder);
            let sink = Arc::clone(&sink);
            let ready = Arc::clone(&ready);
            Sender::new(REQUEST_CAPACITY, |rx| {
                spawn(B::WORKER_NAME, move || {
                    Self::run(rx, &*builder, &sink, &ready)
                })
            })
        };
        Self {
            builder,
            sink,
            stores: StoreRoot::default(),
            synchronous_builds: false,
            ready,
            built_here: Slot::empty(),
            requests,
            retired: Sender::new(RETIRE_CAPACITY, start),
            leaked: Arc::default(),
        }
    }

    /// Look bare file names up in `stores` from the next request on.
    pub fn set_stores(&mut self, stores: StoreRoot) {
        self.stores = stores;
    }

    /// Build on the calling thread, inside [`Self::request`], so the outcome
    /// is there to take on the frame that asks for it. For offline renders,
    /// whose output must not depend on how fast the worker is; a live host
    /// leaves it off, as builds allocate and may read files. A build that
    /// panics then panics in the caller. Set it before the first request: a
    /// build already with the worker still lands, whenever it ends, and is
    /// taken after the one made here.
    pub fn set_synchronous_builds(&mut self, on: bool) {
        self.synchronous_builds = on;
    }

    /// Whether builds run on the calling thread. A stage whose output must
    /// not depend on how fast the reclaimer is either does not wait for
    /// [`Self::has_room`] then.
    pub fn builds_synchronously(&self) -> bool {
        self.synchronous_builds
    }

    /// Ask for what `request` returns, in place of whatever was asked before
    /// and not started yet. `false` when the queue is full: `request` was not
    /// called, and the stage asks again on its next frame.
    #[must_use]
    pub fn request(&mut self, request: impl FnOnce() -> B::Request) -> bool {
        if self.synchronous_builds {
            if let Some(built) = self.builder.build(request(), &self.stores, &self.sink) {
                Self::hand_over(&self.built_here, built);
            }
            return true;
        }
        if self.requests.slots() == 0 {
            return false;
        }
        let job = Job {
            request: request(),
            stores: self.stores.clone(),
        };
        // The only sender: the slot seen free still is.
        self.requests.send(job).is_ok()
    }

    /// The last outcome, if it was not taken yet; a synchronous build's
    /// before the worker's. The box goes back through [`Self::retire`], like
    /// everything else.
    pub fn take(&self) -> Option<Box<B::Output>> {
        self.built_here.take().or_else(|| self.ready.take())
    }

    /// Report `status` as a build would.
    #[cfg(test)]
    pub(crate) fn report(&self, status: B::Status) {
        (self.sink)(status);
    }

    /// The builder, for a stage that makes its synchronous builds itself.
    pub(crate) fn builder(&self) -> &B {
        &self.builder
    }

    /// How many outcomes the worker has left so far, taken or not: for the
    /// tests that wait on it.
    #[cfg(test)]
    pub(crate) fn landed(&self) -> usize {
        self.ready.puts.load(Ordering::Acquire)
    }

    /// Whether the worker has left an outcome to take.
    #[cfg(test)]
    pub(crate) fn has_landed(&self) -> bool {
        !self.ready.ptr.load(Ordering::Relaxed).is_null()
    }

    /// Hold the worker's builds back until the guard is dropped: whatever is
    /// requested meanwhile stays under way, for the tests that look at a stage
    /// then. A stage may take an outcome in the very call that asks for it, so
    /// a worker left alone can always be quicker than the test. Synchronous
    /// builds are not held.
    #[cfg(test)]
    pub(crate) fn hold_builds(&self) -> HeldBuilds<B::Output> {
        self.ready.held.store(true, Ordering::Release);
        HeldBuilds(Arc::clone(&self.ready))
    }

    /// Whether the stage may take a new build: what adopting it retires, and
    /// leaving the path after it, fits in the reclaimer's queue.
    pub fn has_room(&self) -> bool {
        self.retired.slots() >= RETIRE_RESERVE
    }

    /// Hand `retired` to the reclaimer. With its queue full, `retired` is
    /// leaked, or freed here when builds are synchronous.
    pub fn retire(&mut self, retired: B::Retired) {
        if let Err(retired) = self.retired.send(retired) {
            if self.synchronous_builds {
                return;
            }
            // Out of reach of a stage that keeps to `has_room`.
            std::mem::forget(retired);
            self.leaked.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Retirements leaked for want of room in the reclaimer's queue: 0 for a
    /// stage that keeps to [`Self::has_room`].
    pub fn leaked(&self) -> u64 {
        self.leaked.load(Ordering::Relaxed)
    }

    /// Leave `built` in `slot`, merged with what waits there. The only one
    /// to fill `slot`: nothing lands between the two steps.
    fn hand_over(slot: &Slot<B::Output>, built: B::Output) {
        let built = match slot.take() {
            Some(waiting) => B::merge(*waiting, built),
            None => built,
        };
        drop(slot.put(Box::new(built)));
    }

    /// The worker: builds what the requests waiting come to, over and over.
    fn run(
        mut rx: Receiver<Job<B::Request>>,
        builder: &B,
        sink: &StatusSink<B::Status>,
        ready: &Slot<B::Output>,
    ) {
        while let Some(mut latest) = rx.recv() {
            // No more than the queue holds: requests that keep coming as fast
            // as they are merged must not put the build off for ever.
            for _ in 1..REQUEST_CAPACITY {
                let Some(newer) = rx.try_recv() else { break };
                latest = Job {
                    request: B::coalesce(latest.request, newer.request),
                    stores: newer.stores,
                };
            }
            let Job { request, stores } = latest;
            #[cfg(test)]
            while ready.held.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let built = catch_unwind(AssertUnwindSafe(|| {
                if let Some(built) = builder.build(request, &stores, sink) {
                    Self::hand_over(ready, built);
                }
            }));
            if let Err(panic) = built {
                log::error!(
                    "{}: a build panicked ({}); the stage keeps what it plays",
                    B::WORKER_NAME,
                    panic_message(&*panic)
                );
            }
        }
    }
}

/// Drop `value` on a background thread. A panic in its destructor (a
/// contributed backend's, say) must cost neither the thread nor the request or
/// the outcome at hand.
pub(crate) fn discard<T>(value: T) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(|| drop(value))) {
        log::error!("a destructor panicked ({})", panic_message(&*panic));
    }
}

pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&'static str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

/// A thread at background priority, detached: it ends with its queue.
pub(crate) fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> Thread {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            crate::background_pool::enter_background();
            work()
        })
        .unwrap_or_else(|e| panic!("spawn {name}: {e}"))
        .thread()
        .clone()
}

/// The audio thread's end of a queue: a send never allocates, locks or
/// waits.
pub(crate) struct Sender<T> {
    /// `None` only while dropping.
    tx: Option<rtrb::Producer<T>>,
    /// The thread draining the queue.
    thread: Thread,
}

impl<T> Sender<T> {
    /// A queue of `capacity` slots, drained by the thread `start` returns.
    pub(crate) fn new(capacity: usize, start: impl FnOnce(Receiver<T>) -> Thread) -> Self {
        let (tx, rx) = rtrb::RingBuffer::new(capacity);
        Self {
            tx: Some(tx),
            thread: start(Receiver(rx)),
        }
    }

    /// Free slots; only this end takes any.
    fn slots(&self) -> usize {
        self.tx.as_ref().map_or(0, rtrb::Producer::slots)
    }

    /// Queue `value`, or give it back when the queue is full.
    pub(crate) fn send(&mut self, value: T) -> Result<(), T> {
        let Some(tx) = &mut self.tx else {
            return Err(value);
        };
        tx.push(value)
            .map_err(|rtrb::PushError::Full(value)| value)?;
        self.thread.unpark();
        Ok(())
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        // Closed first, so that the thread woken sees it.
        self.tx = None;
        self.thread.unpark();
    }
}

/// The background thread's end of a queue.
pub(crate) struct Receiver<T>(rtrb::Consumer<T>);

impl<T> Receiver<T> {
    pub(crate) fn try_recv(&mut self) -> Option<T> {
        self.0.pop().ok()
    }

    /// The next value, waiting for it on the thread the [`Sender`] wakes.
    /// `None` once the sender is gone and the queue empty.
    pub(crate) fn recv(&mut self) -> Option<T> {
        loop {
            // Read before the queue: a sender seen gone has sent everything.
            let closed = self.0.is_abandoned();
            if let Some(value) = self.try_recv() {
                return Some(value);
            }
            if closed {
                return None;
            }
            // A send or a close since the checks above left its token: this
            // returns at once.
            std::thread::park();
        }
    }
}

/// One boxed value on its way between two threads, held as an atomic
/// pointer: neither end ever waits for the other.
struct Slot<T> {
    ptr: AtomicPtr<T>,
    /// Values left so far, counted once they are in the slot.
    #[cfg(test)]
    puts: std::sync::atomic::AtomicUsize,
    /// See [`StageWorker::hold_builds`].
    #[cfg(test)]
    held: std::sync::atomic::AtomicBool,
    /// Owns a `T` and hands it from thread to thread without sharing it: the
    /// auto traits of a `Mutex<Box<T>>` (`Sync` for a `T` that is `Send`).
    _owns: PhantomData<std::sync::Mutex<Box<T>>>,
}

impl<T> Slot<T> {
    fn empty() -> Self {
        Self {
            ptr: AtomicPtr::new(std::ptr::null_mut()),
            #[cfg(test)]
            puts: Default::default(),
            #[cfg(test)]
            held: Default::default(),
            _owns: PhantomData,
        }
    }

    /// Leave `value` in the slot; returns the one it replaces.
    fn put(&self, value: Box<T>) -> Option<Box<T>> {
        let replaced = self.exchange(Box::into_raw(value));
        #[cfg(test)]
        self.puts.fetch_add(1, Ordering::Release);
        replaced
    }

    /// Take what the slot holds: one load while it is empty.
    fn take(&self) -> Option<Box<T>> {
        if self.ptr.load(Ordering::Relaxed).is_null() {
            return None;
        }
        self.exchange(std::ptr::null_mut())
    }

    fn exchange(&self, new: *mut T) -> Option<Box<T>> {
        let old = self.ptr.swap(new, Ordering::AcqRel);
        // SAFETY: a non-null pointer in the slot came from `Box::into_raw` in
        // `put`, and the swap that takes it out makes this its only owner.
        (!old.is_null()).then(|| unsafe { Box::from_raw(old) })
    }
}

/// See [`StageWorker::hold_builds`].
#[cfg(test)]
#[must_use]
pub(crate) struct HeldBuilds<T>(Arc<Slot<T>>);

#[cfg(test)]
impl<T> Drop for HeldBuilds<T> {
    fn drop(&mut self) {
        self.0.held.store(false, Ordering::Release);
    }
}

impl<T> Drop for Slot<T> {
    fn drop(&mut self) {
        drop(self.take());
    }
}
