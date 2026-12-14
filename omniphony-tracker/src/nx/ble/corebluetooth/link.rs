//! One device's link as this process holds it under CoreBluetooth: up or
//! not, how many times it came up, whether a request of this process is
//! still pending, and whether btleplug's handle is still the system's (see
//! the backend's notes, [`super`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use btleplug::api::{Central as _, CentralEvent, Peripheral as _};
use btleplug::platform::{Adapter, Peripheral};
use futures::StreamExt as _;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::debug;

use crate::nx::ble::stream::Frame;
use crate::nx::error::NxError;

/// How often the link's state is looked at, beside the adapter's events.
/// A look asks btleplug's CoreBluetooth thread, which answers from the
/// system's object at once.
const LOOK_EVERY: Duration = Duration::from_millis(100);

/// How long a release waits for the system to confirm it. The cancel itself
/// is asked at once; CoreBluetooth confirms a link it takes down, but may
/// say nothing of a request that was not connected (one that failed), and
/// btleplug would then wait for ever. Past this, the release stands if the
/// link is not up: well within what the exit leaves (`EXIT_RELEASE`).
const CONFIRM_WAIT: Duration = Duration::from_millis(500);

/// What is known of the device's link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkState {
    pub connected: bool,
    /// How many times the link came up since the watch began: a link is
    /// known by the generation it came up in.
    pub generation: u64,
    /// The generation this process's connection brought up: every link seen
    /// up here is this process's own connection, and its to release.
    pub ours: Option<u64>,
    /// A request of this process is not released while the link is down:
    /// CoreBluetooth keeps a connection request pending until it is
    /// cancelled.
    pub pending: bool,
    /// btleplug's handle is over: its link was seen up and then down (lost,
    /// released, or the radio switched off), or the adapter said it
    /// dropped. btleplug forgets the device whenever its link goes down;
    /// the handle can still reach the device by its identifier once it is
    /// heard again, but its notifications never come back (they go to the
    /// new handle a new discovery gives). Nothing of this process's is left
    /// on it, and it is never used again.
    pub gone: bool,
}

impl LinkState {
    /// Whether the link is up, in generation `generation`.
    pub fn holds(&self, generation: u64) -> bool {
        self.connected && !self.gone && self.generation == generation
    }

    /// Whether the link up now is one this process brought up.
    pub fn ours_up(&self) -> bool {
        self.ours.is_some_and(|g| self.holds(g))
    }

    /// The state once the link is seen `connected`, with a request of this
    /// process `held` or not, and whether the adapter said the handle
    /// `dropped`. A handle is over for good once its link is seen going
    /// down, the adapter's events missed or not. A link seen coming up is a
    /// new generation, this process's.
    pub(super) fn seen(self, connected: bool, held: bool, dropped: bool) -> Self {
        let gone = self.gone || dropped || (self.connected && !connected);
        let connected = connected && !gone;
        let generation = if connected && !self.connected {
            self.generation + 1
        } else {
            self.generation
        };
        Self {
            connected,
            generation,
            ours: if connected {
                Some(generation)
            } else {
                self.ours
            },
            pending: held && !connected && !gone,
            gone,
        }
    }
}

/// The watch of one device; clones share it. Its task ends with the last.
#[derive(Clone)]
pub struct DeviceLink {
    inner: Arc<Inner>,
}

struct Inner {
    peripheral: Peripheral,
    state: watch::Sender<LinkState>,
    /// Whether a request of this process is held: set when one is made,
    /// cleared by its release.
    held: AtomicBool,
    /// The adapter said the device's link dropped (its handle is over).
    dropped: AtomicBool,
    /// One look at a time, from its read to its store: btleplug's
    /// CoreBluetooth thread answers in order, so a read is never applied over
    /// a newer one (an old "down" over a fresh "up" would end the handle with
    /// a link of this process's still up on it).
    looking: tokio::sync::Mutex<()>,
    /// The watch, set once it is started.
    task: OnceLock<tokio::task::JoinHandle<()>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(task) = self.task.get() {
            task.abort();
        }
    }
}

impl DeviceLink {
    /// Follow `target`'s link, on `adapter`, from now on: started before it
    /// is looked at or made. Its state is looked at now and then, and at
    /// once when the adapter says the link dropped. (The adapter's events
    /// can be missed if they come faster than they are read, as they may
    /// while a scan runs: a look that finds the link down after it was up
    /// is what ends the handle then.)
    pub async fn open(adapter: &Adapter, target: &Peripheral) -> Result<Self, NxError> {
        let mut events = adapter.events().await?;
        let id = target.id();
        let (state, _) = watch::channel(LinkState::default());
        // Built whole before its watch starts: a watch that ran first would
        // find nothing to look at and end.
        let inner = Arc::new(Inner {
            peripheral: target.clone(),
            state,
            held: AtomicBool::new(false),
            dropped: AtomicBool::new(false),
            looking: tokio::sync::Mutex::new(()),
            task: OnceLock::new(),
        });
        let weak = Arc::downgrade(&inner);
        let task = tokio::spawn(async move {
            let mut looks = tokio::time::interval(LOOK_EVERY);
            // Until the adapter's events end: looks alone then.
            let mut following = true;
            loop {
                let dropped = tokio::select! {
                    event = events.next(), if following => match event {
                        Some(CentralEvent::DeviceDisconnected(gone)) => gone == id,
                        Some(_) => continue,
                        None => {
                            following = false;
                            continue;
                        }
                    },
                    _ = looks.tick() => false,
                };
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if dropped {
                    inner.dropped.store(true, Ordering::Relaxed);
                }
                inner.look().await;
            }
        });
        let _ = inner.task.set(task);
        Ok(Self { inner })
    }

    pub fn state(&self) -> LinkState {
        *self.inner.state.borrow()
    }

    pub fn changes(&self) -> watch::Receiver<LinkState> {
        self.inner.state.subscribe()
    }

    /// The state now.
    pub async fn sync(&self) -> Result<LinkState, NxError> {
        Ok(self.inner.look().await)
    }

    /// Ask the system for the link. It answers once the link is up, or once
    /// the system gives the request up (a refusal, a failed pairing, the
    /// handle over); a tracker asleep keeps it pending, with no time limit.
    /// The request is held from before it is made: dropped while pending, it
    /// is still this process's to cancel ([`DeviceLink::disconnect`]).
    pub async fn connect(&self) -> Result<LinkState, btleplug::Error> {
        self.inner.held.store(true, Ordering::Relaxed);
        self.inner.peripheral.connect().await?;
        Ok(self.inner.look().await)
    }

    /// Cancel this process's connection: its link, up or pending, and what
    /// it subscribed. Other applications' links are left as they are. The
    /// cancel is asked whatever becomes of this call (it runs on its own);
    /// its confirmation is waited for [`CONFIRM_WAIT`] at most. A link still
    /// up then is not released.
    pub async fn disconnect(&self) -> Result<(), NxError> {
        let peripheral = self.inner.peripheral.clone();
        let cancel = tokio::spawn(async move { peripheral.disconnect().await });
        match tokio::time::timeout(CONFIRM_WAIT, cancel).await {
            Ok(Ok(asked)) => asked?,
            Ok(Err(e)) => debug!(%e, "the release did not run to its end"),
            Err(_) => debug!("the release was asked, not confirmed yet"),
        }
        let held = self.inner.held.swap(false, Ordering::Relaxed);
        let now = self.inner.look().await;
        if now.connected {
            self.inner.held.store(held, Ordering::Relaxed);
            return Err(NxError::Bt(btleplug::Error::RuntimeError(
                "the link is still up after its release".into(),
            )));
        }
        Ok(())
    }

    /// The notifications of the device's characteristic `uuid` (of service
    /// `service`). The second half answers once they are taken, so that what
    /// makes the device notify (a start command) is sent after, and none is
    /// lost; it fails if the notifications cannot be taken. A notification
    /// that finds the stream full is dropped.
    pub fn frames(
        &self,
        service: uuid::Uuid,
        uuid: uuid::Uuid,
    ) -> (
        impl futures::Stream<Item = Frame> + use<>,
        oneshot::Receiver<()>,
    ) {
        const QUEUE: usize = 64;
        let (frames, mut rx) = mpsc::channel(QUEUE);
        let (ready, taken) = oneshot::channel();
        let peripheral = self.inner.peripheral.clone();
        // Ends once the stream is dropped (its queue closed). btleplug's own
        // never ends: it lives as long as the handle.
        tokio::spawn(async move {
            let Ok(mut notifications) = peripheral.notifications().await else {
                return;
            };
            if ready.send(()).is_err() {
                return;
            }
            loop {
                let n = tokio::select! {
                    n = notifications.next() => n,
                    // Not left waiting for a notification to find out.
                    _ = frames.closed() => return,
                };
                let Some(n) = n else {
                    return;
                };
                if n.uuid != uuid || n.service_uuid != service {
                    continue;
                }
                if let Err(mpsc::error::TrySendError::Closed(_)) =
                    frames.try_send(Frame { bytes: n.value })
                {
                    return;
                }
            }
        });
        (futures::stream::poll_fn(move |cx| rx.poll_recv(cx)), taken)
    }
}

impl Inner {
    async fn look(&self) -> LinkState {
        let _one_at_a_time = self.looking.lock().await;
        // A read btleplug cannot make says the link is down: nothing is sent
        // on a link not seen up.
        let connected = self.peripheral.is_connected().await.unwrap_or(false);
        let held = self.held.load(Ordering::Relaxed);
        let dropped = self.dropped.load(Ordering::Relaxed);
        let mut now = LinkState::default();
        self.state.send_if_modified(|state| {
            let next = state.seen(connected, held, dropped);
            now = next;
            let changed = next != *state;
            *state = next;
            changed
        });
        now
    }
}

#[cfg(test)]
mod tests {
    use super::LinkState;

    #[test]
    fn every_link_seen_up_is_a_new_generation_of_this_process() {
        let s = LinkState::default().seen(false, false, false);
        assert_eq!(s, LinkState::default());
        // Asked for, the tracker asleep: pending, this process's to cancel.
        let asked = s.seen(false, true, false);
        assert!(asked.pending && !asked.ours_up() && !asked.gone);
        let up = asked.seen(true, true, false);
        assert_eq!((up.generation, up.ours), (1, Some(1)));
        assert!(up.holds(1) && up.ours_up() && !up.pending);
        // Still up: the same link.
        assert_eq!(up.seen(true, true, false), up);
        // Cancelled while pending: nothing of this process's is left, and
        // the handle, never up, may still be used.
        let cancelled = asked.seen(false, false, false);
        assert!(!cancelled.pending && !cancelled.ours_up() && !cancelled.gone);
        // Failed (the system ended the request): the same.
        let failed = asked.seen(false, true, false);
        assert!(!failed.gone);
    }

    /// A link seen up then down ends the handle, though the adapter's event
    /// was missed: btleplug forgot the device, and a handle that reached it
    /// again would never be notified.
    #[test]
    fn a_link_seen_going_down_ends_the_handle_without_the_event() {
        let up = LinkState::default().seen(true, true, false);
        let down = up.seen(false, true, false);
        assert!(down.gone && !down.pending && !down.holds(1));
        // Reached again through the identifier: still over.
        let again = down.seen(true, true, false);
        assert!(again.gone && !again.connected && !again.ours_up());
    }

    /// A handle whose link dropped is over: nothing pending is left on it,
    /// and it is never seen up again, whatever a later look reads.
    #[test]
    fn a_dropped_handle_is_over_for_good() {
        let up = LinkState::default().seen(true, true, false);
        let lost = up.seen(false, true, true);
        assert!(lost.gone && !lost.pending && !lost.connected && !lost.holds(1));
        let after = lost.seen(true, true, false);
        assert!(after.gone && !after.connected && !after.ours_up());
        assert_eq!(after.generation, 1);
        // Dropped between two looks that both read it up.
        let dropped = up.seen(true, true, true);
        assert!(dropped.gone && !dropped.holds(1) && !dropped.ours_up());
    }
}
