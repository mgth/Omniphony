//! What this process left with the system's Bluetooth stack and could not
//! release yet: a discovery whose stop failed, or a link made here whose
//! disconnect failed. Each is asked again, with a growing pause, beside
//! whatever runs meanwhile (a stream, a scan on another adapter) until the
//! stack takes it. The process's exit ends the discoveries anyway (under
//! BlueZ, with its bus connections). A notification registration needs none:
//! it goes when its handle is dropped ([`super::subscribe`]).

use std::time::{Duration, Instant};

use futures::FutureExt as _;
use tracing::debug;

use super::{DeviceLink, Discovery};
use crate::nx::NxError;

/// How long the stack has to answer one release.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);
/// The pause after a first failure, doubled after each next one up to
/// [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

pub enum Release {
    /// This process's discovery on adapter `adapter` (`hci0`). Only BlueZ's
    /// discovery is a session that outlives a failed stop.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Discovery {
        discovery: Discovery,
        adapter: String,
    },
    /// A link a request of this process brought up (its `generation`), or
    /// that request still pending (`None`), whose disconnect or cancel
    /// failed. Released only while that link is still up and this
    /// process's, or that request still pending or come up since as this
    /// process's: a link of the same tracker taken up by the next session
    /// is never touched (the retry is dropped before it is reused).
    Link {
        link: DeviceLink,
        generation: Option<u64>,
        address: String,
    },
}

/// Disconnect `link` (or cancel its pending request) if what is there now is
/// still what was queued, as above; done otherwise (lost, failed, or
/// someone else's now).
async fn release_link(link: &DeviceLink, generation: Option<u64>) -> Result<(), NxError> {
    if link.state().gone {
        return Ok(());
    }
    let state = link.sync().await?;
    let ours = match generation {
        Some(g) => state.ours == Some(g) && state.holds(g),
        None => state.pending || state.ours_up(),
    };
    if !ours {
        return Ok(());
    }
    link.disconnect().await
}

impl Release {
    async fn attempt(&self) -> bool {
        let released = match self {
            Self::Discovery { discovery, adapter } => {
                tokio::time::timeout(ATTEMPT_TIMEOUT, discovery.stop(adapter)).await
            }
            Self::Link {
                link, generation, ..
            } => tokio::time::timeout(ATTEMPT_TIMEOUT, release_link(link, *generation)).await,
        };
        match released {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                debug!("{}: release failed: {e}", self.what());
                false
            }
            Err(_) => {
                debug!("{}: release timed out", self.what());
                false
            }
        }
    }

    fn what(&self) -> String {
        match self {
            Self::Discovery { adapter, .. } => format!("discovery on {adapter}"),
            Self::Link { address, .. } => format!("link to {address}"),
        }
    }
}

struct Queued {
    release: Release,
    due: Instant,
    backoff: Duration,
}

#[derive(Default)]
pub struct Releases {
    queued: Vec<Queued>,
    /// The attempts running in the background ([`Releases::poll`]).
    running: Option<tokio::task::JoinHandle<Vec<(Queued, bool)>>>,
}

impl Releases {
    /// Keep `release` until the stack takes it; first asked at the next
    /// [`Releases::poll`] or [`Releases::flush`].
    pub fn push(&mut self, release: Release) {
        self.queued.push(Queued {
            release,
            due: Instant::now(),
            backoff: FIRST_BACKOFF,
        });
    }

    /// Whether a release `which` matches is kept.
    pub fn holds(&self, which: impl Fn(&Release) -> bool) -> bool {
        self.queued.iter().any(|q| which(&q.release))
    }

    /// Forget the releases `adopted` matches: what is about to be used again
    /// (a discovery started afresh) is not
    /// released behind its new user. The attempts running are waited for
    /// first, so none of them lands after. Whether any was still kept.
    pub async fn adopt(&mut self, adopted: impl Fn(&Release) -> bool) -> bool {
        self.wait_running().await;
        let before = self.queued.len();
        self.queued.retain(|q| !adopted(&q.release));
        self.queued.len() != before
    }

    /// Cancel-safe: dropped while waiting, the attempts stay this queue's.
    async fn wait_running(&mut self) {
        let Some(running) = &mut self.running else {
            return;
        };
        let done = running.await;
        self.running = None;
        if let Ok(done) = done {
            self.settle(done);
        }
    }

    /// Without waiting: take in what the attempts running have done, and
    /// start the ones due, in the background.
    pub fn poll(&mut self) {
        if self.running.as_ref().is_some_and(|t| t.is_finished()) {
            let done = self.running.take().expect("checked above");
            if let Some(Ok(done)) = done.now_or_never() {
                self.settle(done);
            }
        }
        let now = Instant::now();
        if self.running.is_some() || !self.queued.iter().any(|q| q.due <= now) {
            return;
        }
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.queued)
            .into_iter()
            .partition(|q| q.due <= now);
        self.queued = later;
        if !due.is_empty() {
            self.running = Some(tokio::spawn(attempt_all(due)));
        }
    }

    /// Wait for the attempts running, then ask the ones due, all at once: a
    /// release that keeps failing holds back a session boundary at most once
    /// per pause.
    pub async fn flush(&mut self) {
        self.wait_running().await;
        let now = Instant::now();
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.queued)
            .into_iter()
            .partition(|q| q.due <= now);
        self.queued = later;
        if !due.is_empty() {
            let done = attempt_all(due).await;
            self.settle(done);
        }
    }

    fn settle(&mut self, done: Vec<(Queued, bool)>) {
        let now = Instant::now();
        for (mut q, released) in done {
            if released {
                debug!("{}: released", q.release.what());
                continue;
            }
            q.due = now + q.backoff;
            q.backoff = (q.backoff * 2).min(MAX_BACKOFF);
            self.queued.push(q);
        }
    }
}

impl Drop for Releases {
    fn drop(&mut self) {
        if let Some(running) = &self.running {
            running.abort();
        }
    }
}

async fn attempt_all(all: Vec<Queued>) -> Vec<(Queued, bool)> {
    let released = futures::future::join_all(all.iter().map(|q| q.release.attempt())).await;
    all.into_iter().zip(released).collect()
}
