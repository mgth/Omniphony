//! What commands are issued under: whether the renderer has said what it is.
//!
//! From a connection, or the loss of a link, to the renderer's first state,
//! the Studio shows nothing of the renderer's, and does not know what answers
//! there. A command given meanwhile would change a setting nobody has seen,
//! on a renderer nobody knows, so it is not sent.
//!
//! - [`Said`] is what the renderer has said of itself, kept with the model. It
//!   publishes what a command is issued under ([`Issued`]) in [`Shown`].
//! - [`ControlTx::send`], the one way into the control queue, stamps each
//!   command with it.
//! - The listener sends by the stamp ([`is_sent`]), and asks for the state
//!   again when it does not: the command was shown when it was given.
//!
//! What the Studio sends by itself waits at its source until the renderer is
//! known ([`ControlTx::issued`]).
//!
//! `quit` is outside all of it: it is for the renderer connected to, whichever
//! it is, and the exit paths count on it.

use std::sync::mpsc::{Receiver, RecvTimeoutError, SendError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::Control;
use super::dispatch::Live;
use crate::osc_contract;

/// What a command is issued under.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Issued {
    /// The renderer has not said yet what it is.
    #[default]
    Unknown,
    /// It has, and is sent plain messages.
    Plain,
}

/// What a command issued now is issued under. Written with the model, by
/// whoever holds it. Apart from the model, whose lock many a command site
/// holds while it sends.
#[derive(Debug, Default)]
pub(crate) struct Shown(Mutex<Issued>);

impl Shown {
    pub(crate) fn issued(&self) -> Issued {
        *self.0.lock().unwrap()
    }
}

/// What the renderer has said of itself, as far as commands go. Part of the
/// model.
#[derive(Debug, Default)]
pub(crate) struct Said {
    /// Its contract revision; 0 for an engine that has none.
    revision: Option<u32>,
    shown: Arc<Shown>,
    /// The log said that a command was not sent.
    unsent_told: bool,
}

impl Said {
    /// Whether this command that is not sent is the first since the renderer
    /// was last lost or connected to: a drag is one line in the log.
    pub(super) fn first_unsent(&mut self) -> bool {
        !std::mem::replace(&mut self.unsent_told, true)
    }

    pub(crate) fn issued(&self) -> Issued {
        match self.revision {
            None => Issued::Unknown,
            Some(_) => Issued::Plain,
        }
    }

    fn publish(&self) {
        *self.shown.0.lock().unwrap() = self.issued();
    }

    pub(crate) fn capabilities(&mut self, revision: Option<u32>) {
        self.revision = revision;
        self.publish();
    }

    /// A whole snapshot came. `counted`: its engine counts its state
    /// (`STATE_GENERATION`), so it has capabilities too, and if they are not
    /// here they were lost on the way. Any other engine that has announced
    /// none by now has none to announce.
    pub(crate) fn snapshot_complete(&mut self, counted: bool) {
        if self.revision.is_none() && !counted {
            self.revision = Some(0);
            self.publish();
        }
    }

    /// The link to the renderer was lost: what answers next may be another
    /// one, so it has to say again what it is. Whether it had.
    pub(crate) fn link_lost(&mut self) -> bool {
        if self.issued() != Issued::Plain {
            return false;
        }
        self.revision = None;
        self.unsent_told = false;
        self.publish();
        true
    }

    /// For the model that follows a reset: nothing said yet, published in the
    /// same place.
    pub(crate) fn of_next_renderer(&mut self) -> Self {
        let next = Self {
            revision: None,
            unsent_told: false,
            shown: self.shown.clone(),
        };
        next.publish();
        next
    }

    /// Where this is published.
    pub(crate) fn shown(&self) -> Arc<Shown> {
        self.shown.clone()
    }
}

/// A command in the control queue, with what it was issued under.
#[derive(Clone, Debug)]
pub(crate) struct Queued {
    pub issued: Issued,
    pub control: Control,
}

/// The control queue: the way in for the commands issued under what the model
/// `live` shows, and the end the listener sends from.
pub fn control_queue(live: &Live) -> (ControlTx, Outbox) {
    let (tx, rx) = std::sync::mpsc::channel();
    let shown = live.said.shown.clone();
    (ControlTx { tx, shown }, Outbox(rx))
}

/// The sending end of the control queue.
pub struct Outbox(Receiver<Queued>);

impl Outbox {
    pub(crate) fn next(&self) -> Option<Queued> {
        self.0.try_recv().ok()
    }

    /// The commands alone, for a test of what is given.
    pub fn try_iter(&self) -> impl Iterator<Item = Control> + '_ {
        self.0.try_iter().map(|queued| queued.control)
    }

    pub fn try_recv(&self) -> Result<Control, TryRecvError> {
        self.0.try_recv().map(|queued| queued.control)
    }

    pub fn recv_timeout(&self, patience: Duration) -> Result<Control, RecvTimeoutError> {
        self.0.recv_timeout(patience).map(|queued| queued.control)
    }
}

/// The way into the control queue.
#[derive(Clone)]
pub struct ControlTx {
    tx: Sender<Queued>,
    shown: Arc<Shown>,
}

impl ControlTx {
    /// Queue `control`, issued under [`Self::issued`].
    pub fn send(&self, control: Control) -> Result<(), SendError<Control>> {
        let issued = self.issued();
        let queued = Queued { issued, control };
        self.tx
            .send(queued)
            .map_err(|SendError(queued)| SendError(queued.control))
    }

    /// Queue `control` as one given earlier, under `issued`.
    #[cfg(test)]
    pub(crate) fn send_issued(&self, issued: Issued, control: Control) {
        self.tx.send(Queued { issued, control }).unwrap();
    }

    /// What a command sent now is issued under.
    pub fn issued(&self) -> Issued {
        self.shown.issued()
    }
}

/// Whether a command `issued` earlier is sent to the renderer there `now`:
/// known then, and still.
pub(super) fn is_sent(issued: Issued, now: Issued, address: &str) -> bool {
    !needs_known(address) || (issued, now) == (Issued::Plain, Issued::Plain)
}

/// Whether the rule above is for a message to `address`: every control but
/// `quit`.
pub(super) fn needs_known(address: &str) -> bool {
    address.starts_with("/omniphony/control/") && address != osc_contract::CONTROL_QUIT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_sent_to_a_renderer_known_when_it_was_given_and_still() {
        use Issued::{Plain, Unknown};
        for (issued, now) in [
            (Unknown, Unknown),
            (Unknown, Plain),
            (Plain, Unknown),
            (Plain, Plain),
        ] {
            let sent = is_sent(issued, now, osc_contract::CONTROL_GAIN);
            assert_eq!(sent, issued == Plain && now == Plain, "{issued:?} {now:?}");
            // Whatever the renderer is, `quit` stops it.
            assert!(is_sent(issued, now, osc_contract::CONTROL_QUIT));
        }
    }

    /// An engine with no capabilities to announce is known by the end of its
    /// state; one that counts its state has some, and they were lost.
    #[test]
    fn an_engine_that_announces_nothing_is_an_older_one() {
        let mut said = Said::default();
        said.snapshot_complete(true);
        assert_eq!(said.issued(), Issued::Unknown);
        said.snapshot_complete(false);
        assert_eq!(said.issued(), Issued::Plain);
    }

    #[test]
    fn a_renderer_lost_or_replaced_has_to_say_again_what_it_is() {
        let mut said = Said::default();
        assert!(!said.link_lost());
        said.capabilities(Some(0));
        assert_eq!(said.shown.issued(), Issued::Plain);
        assert!(said.link_lost());
        assert_eq!(said.shown.issued(), Issued::Unknown);
        assert!(!said.link_lost(), "once");
        // Whether or not a command was sent in between.
        assert!(said.first_unsent() && !said.first_unsent());
        said.capabilities(Some(0));
        assert!(!said.first_unsent(), "given before, looked at after");
        assert!(said.link_lost() && said.first_unsent());
        said.capabilities(Some(0));
        let mut next = said.of_next_renderer();
        assert_eq!(said.shown.issued(), Issued::Unknown, "in the same place");
        next.capabilities(Some(17));
        assert_eq!(said.shown.issued(), Issued::Plain);
    }
}
