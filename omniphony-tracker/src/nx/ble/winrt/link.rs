//! One device's link as this process holds it under WinRT: up or not, how
//! many times it came up, and whether this process still holds the device
//! (see the backend's notes, [`super`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use btleplug::api::{Central as _, CentralEvent, Peripheral as _};
use btleplug::platform::{Adapter, Peripheral};
use futures::StreamExt as _;
use tokio::sync::{mpsc, oneshot, watch};

use crate::nx::ble::stream::Frame;
use crate::nx::error::NxError;

/// How often the link's state is looked at, beside the adapter's events.
/// btleplug keeps it in memory, updated from Windows' own connection-status
/// events: a look costs nothing.
const LOOK_EVERY: Duration = Duration::from_millis(100);

/// What is known of the device's link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkState {
    pub connected: bool,
    /// How many times the link came up since the watch began: a link is
    /// known by the generation it came up in.
    pub generation: u64,
    /// The generation this process holds a reference on. btleplug only
    /// follows a link once this process connected (its flag says whether
    /// the system's link is up, whoever else uses it): every link seen up
    /// here is one this process holds, and may release.
    pub ours: Option<u64>,
    /// This process holds the device while its link is down: Windows brings
    /// the link back when the tracker advertises, unless it is released.
    pub pending: bool,
    /// Never set under WinRT: the watch follows btleplug's peripheral, which
    /// outlives an adapter going away (its link goes down instead).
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

    /// The state once the link is seen `connected`, with the device `held`
    /// by this process or not, and whether it was seen `dropped` since the
    /// last look (the adapter's events: a link lost and brought back by
    /// Windows between two looks). A link seen coming up, or up again after
    /// a drop, is a new generation, held by this process.
    pub(super) fn seen(self, connected: bool, held: bool, dropped: bool) -> Self {
        let generation = if connected && (!self.connected || dropped) {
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
            pending: held && !connected,
            gone: false,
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
    /// Whether this process holds the device: set by a connection made here,
    /// cleared by its release.
    held: AtomicBool,
    /// The adapter said the link dropped since the last look.
    dropped: AtomicBool,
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
    /// once when the adapter says the link dropped: a drop and a reconnect
    /// between two looks still make a new generation. (The adapter's events
    /// can be missed if they come faster than they are read: the looks are
    /// what is left then.)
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
            task: OnceLock::new(),
        });
        let weak = Arc::downgrade(&inner);
        let task = tokio::spawn(async move {
            let mut looks = tokio::time::interval(LOOK_EVERY);
            // Until the adapter's events end (the adapter replaced): looks
            // alone then.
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

    /// The state now. Never fails: btleplug answers from memory.
    pub async fn sync(&self) -> Result<LinkState, NxError> {
        Ok(self.inner.look().await)
    }

    /// Ask Windows for the link (the device's services, uncached: they need
    /// it). It answers once the link is up or the attempt failed (a tracker
    /// asleep: unreachable); nothing stays pending after the call returns.
    pub async fn connect(&self) -> Result<LinkState, btleplug::Error> {
        let made = self.inner.peripheral.connect().await;
        if made.is_ok() {
            self.inner.hold(true);
        }
        made?;
        Ok(self.inner.look().await)
    }

    /// Release this process's hold on the device: its link, up or not, and
    /// what it subscribed. Other applications' links are left as they are.
    pub async fn disconnect(&self) -> Result<(), NxError> {
        self.inner.peripheral.disconnect().await?;
        self.inner.hold(false);
        self.inner.look().await;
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
        // never ends: it lives as long as the device's object.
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
    fn hold(&self, held: bool) {
        self.held.store(held, Ordering::Relaxed);
    }

    async fn look(&self) -> LinkState {
        // A read btleplug cannot make (it never fails today) says the link
        // is down: nothing is sent on a link not seen up.
        let connected = self.peripheral.is_connected().await.unwrap_or(false);
        let held = self.held.load(Ordering::Relaxed);
        // Taken by this look whatever it sees: a drop already followed by a
        // look that saw the link down is not counted again.
        let dropped = self.dropped.swap(false, Ordering::Relaxed);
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
        let up = s.seen(true, true, false);
        assert_eq!((up.generation, up.ours), (1, Some(1)));
        assert!(up.holds(1) && up.ours_up() && !up.pending);
        // Still up: the same link.
        assert_eq!(up.seen(true, true, false), up);
        // Lost, the device still held: Windows may bring it back.
        let lost = up.seen(false, true, true);
        assert!(!lost.holds(1) && !lost.ours_up() && lost.pending);
        // Back: another link, which a session on the first does not hold.
        let back = lost.seen(true, true, false);
        assert_eq!((back.generation, back.ours), (2, Some(2)));
        assert!(!back.holds(1) && back.ours_up());
        // Released: nothing of this process's is left.
        let released = back.seen(false, false, true);
        assert!(!released.pending && !released.ours_up());
    }

    /// Dropped and brought back between two looks: up both times, but not
    /// the same link, and a session on the first no longer holds it.
    #[test]
    fn a_drop_between_two_looks_is_a_new_link() {
        let up = LinkState::default().seen(true, true, false);
        let back = up.seen(true, true, true);
        assert_eq!((back.generation, back.ours), (2, Some(2)));
        assert!(!back.holds(1) && back.holds(2) && back.ours_up());
    }
}
