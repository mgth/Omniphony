//! Guarded sends: a command says which renderer and profile it was issued for.
//!
//! A command is issued against what the Studio shows: one engine instance, one
//! profile. By the time it arrives, the Studio may have reconnected, another
//! instance may have the port, or another client may have switched profile.
//! Only the engine knows what is current when it applies a command, so each
//! one leaves in a bundle opened by the pair of the `/state/profiles` shown
//! when it was issued (`osc_contract::CONTROL_GUARD`), and the engine refuses
//! it when that pair is no longer its own.
//!
//! - [`Said`] is what the renderer has said of itself, kept with the model. It
//!   publishes what a command is issued under ([`Issued`]) in [`Shown`].
//! - [`ControlTx::send`], the one way into the control queue, stamps each
//!   command with it.
//! - [`ControlTx::pinned`] keeps one stamp for a piece of work that reads the
//!   model, then sends: whatever the listener receives meanwhile, a command is
//!   never stamped newer than what it was decided on.
//! - The listener, the one encoder, sends by the stamp ([`route`]).
//!
//! A command issued before the renderer has said what it is is not sent: it
//! could go neither plain nor guarded. What the Studio sends by itself waits
//! for that at its source ([`ControlTx::issued`]).
//!
//! `quit` is outside all of it: it is for the renderer connected to, whichever
//! it is, and the exit paths count on it.

use std::cell::Cell;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SendError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rosc::{OscMessage, OscPacket, OscType, encoder};

use super::Control;
use crate::model::live::Live;
use crate::osc_contract;

/// What a guard names: the pair of one `/state/profiles`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    instance_epoch: i32,
    /// A u32 count, carried as the same 32 bits in an OSC int. Compared for
    /// equality only.
    profile_generation: i32,
}

impl Owner {
    /// The pair of a `/state/profiles` document; `None` from an engine older
    /// than [`osc_contract::GUARD_SINCE_REVISION`].
    fn of_profiles(document: &str) -> Option<Self> {
        let document: serde_json::Value = serde_json::from_str(document).ok()?;
        let epoch = document.get("instance_epoch")?.as_i64()?;
        let generation = document.get("generation")?.as_u64()?;
        Some(Self {
            instance_epoch: i32::try_from(epoch).ok()?,
            profile_generation: u32::try_from(generation).ok()? as i32,
        })
    }
}

/// What a command is issued under.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Issued {
    /// The renderer has not said yet what it is, or which pair a guard names.
    #[default]
    Unknown,
    /// An engine older than guards.
    Plain,
    /// An engine that checks guards, and the pair it showed.
    Guarded(Owner),
}

/// What a command issued now is issued under, and how many the engine has
/// refused as meant for another owner. Written with the model, by whoever
/// holds it. Apart from the model, whose lock many a command site holds while
/// it sends.
#[derive(Debug, Default)]
pub(crate) struct Shown(Mutex<(Issued, u64)>);

impl Shown {
    pub(crate) fn issued(&self) -> Issued {
        self.0.lock().unwrap().0
    }

    fn refusals(&self) -> u64 {
        self.0.lock().unwrap().1
    }
}

/// What the renderer has said of itself, as far as guards go. Part of the
/// model.
#[derive(Debug, Default)]
pub(crate) struct Said {
    /// Its contract revision; 0 for an engine that has none.
    revision: Option<u32>,
    owner: Option<Owner>,
    refusals: u64,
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
        match (self.revision, self.owner) {
            (None, _) => Issued::Unknown,
            (Some(revision), _) if revision < osc_contract::GUARD_SINCE_REVISION => Issued::Plain,
            (Some(_), Some(owner)) => Issued::Guarded(owner),
            (Some(_), None) => Issued::Unknown,
        }
    }

    fn publish(&self) {
        *self.shown.0.lock().unwrap() = (self.issued(), self.refusals);
    }

    pub(crate) fn capabilities(&mut self, revision: Option<u32>) {
        self.revision = revision;
        self.publish();
    }

    /// A `/state/profiles`. Whether it names another engine instance than the
    /// one before.
    pub(crate) fn profiles(&mut self, document: &str) -> bool {
        let owner = Owner::of_profiles(document);
        let another = matches!(
            (self.owner, owner),
            (Some(before), Some(now)) if before.instance_epoch != now.instance_epoch
        );
        self.owner = owner;
        self.publish();
        another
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
    /// one, so it has to say again what it is. Whether it had. The owner is
    /// kept, to tell another instance by.
    pub(crate) fn link_lost(&mut self) -> bool {
        if self.issued() == Issued::Unknown {
            return false;
        }
        self.revision = None;
        self.unsent_told = false;
        self.publish();
        true
    }

    /// The engine refused a command as meant for another owner.
    pub(crate) fn refused(&mut self) {
        self.refusals = self.refusals.wrapping_add(1);
        self.publish();
    }

    /// For the model that follows a reset: nothing said yet, published in the
    /// same place.
    pub(crate) fn of_next_renderer(&mut self) -> Self {
        let next = Self {
            revision: None,
            unsent_told: false,
            owner: None,
            refusals: self.refusals,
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

thread_local! {
    static PINNED: Cell<Option<Issued>> = const { Cell::new(None) };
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

    /// What a command sent from this thread now is issued under: what is
    /// shown, or what was when the work it is part of began
    /// ([`Self::pinned`]).
    pub fn issued(&self) -> Issued {
        PINNED.get().unwrap_or_else(|| self.shown.issued())
    }

    /// Whether what is sent from this thread now reaches the renderer: it was
    /// known when the work began, and has not been lost since.
    pub fn renderer_known(&self) -> bool {
        self.issued() != Issued::Unknown && self.shown.issued() != Issued::Unknown
    }

    /// Run `work`, which reads the model and then sends: everything it queues
    /// from this thread is issued under what is shown now, before it reads.
    /// If the renderer moves on meanwhile, the engine refuses what was decided
    /// on the state before. Inside another one, it changes nothing.
    pub fn pinned<R>(&self, work: impl FnOnce() -> R) -> R {
        struct Unpin(Option<Issued>);
        impl Drop for Unpin {
            fn drop(&mut self) {
                PINNED.set(self.0);
            }
        }
        let _unpin = Unpin(PINNED.get());
        PINNED.set(Some(self.issued()));
        work()
    }

    /// A mark to keep with something sent now that must not be lost.
    pub(crate) fn mark(&self) -> Mark {
        Mark {
            issued: self.issued(),
            refusals: self.shown.refusals(),
        }
    }

    /// Whether what was sent at `mark` may have been refused as meant for
    /// another owner, and there is now another one to send it for. The
    /// refusal does not say of which command it is.
    pub(crate) fn refused_since(&self, mark: Mark) -> bool {
        let issued = self.issued();
        self.shown.refusals() != mark.refusals && issued != Issued::Unknown && issued != mark.issued
    }
}

/// See [`ControlTx::mark`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mark {
    issued: Issued,
    refusals: u64,
}

/// How the listener sends a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sending {
    Plain,
    Guarded(Owner),
}

/// How a command `issued` earlier is sent to the renderer there `now`. `None`:
/// it is not, being for another renderer, or for one that had not said yet
/// what it is.
///
/// A guarded one goes to an engine not known yet: whichever it is, it refuses
/// the bundle if it is not the one named, or ignores it.
pub(super) fn route(issued: Issued, now: Issued, address: &str) -> Option<Sending> {
    if !needs_known(address) {
        return Some(Sending::Plain);
    }
    match issued {
        Issued::Unknown => None,
        Issued::Plain => (now == Issued::Plain).then_some(Sending::Plain),
        Issued::Guarded(owner) => (now != Issued::Plain).then_some(Sending::Guarded(owner)),
    }
}

/// Whether the rule above is for a message to `address`: every control but
/// `quit`.
pub(super) fn needs_known(address: &str) -> bool {
    address.starts_with("/omniphony/control/") && address != osc_contract::CONTROL_QUIT
}

/// `#bundle`, then the timetag that means "at once", the one a guard takes.
const BUNDLE_HEAD: [u8; 16] = *b"#bundle\0\0\0\0\0\0\0\0\x01";

/// Encodes commands into buffers it keeps: once they have grown, encoding one
/// allocates nothing.
#[derive(Default)]
pub(super) struct Encoder {
    out: Vec<u8>,
    /// A bundle's head and guard, for the owner last sent for.
    opening: Vec<u8>,
    opening_for: Option<Owner>,
    /// The last address, for its room: an `OscMessage` owns its address, and
    /// a command's is most often a constant.
    addr: String,
}

impl Encoder {
    /// `args` to `address`, as `sending` says ([`Self::encode`]).
    pub(super) fn encode_message(
        &mut self,
        sending: Sending,
        address: &str,
        args: Vec<OscType>,
    ) -> &[u8] {
        let mut addr = std::mem::take(&mut self.addr);
        addr.clear();
        addr.push_str(address);
        let message = OscPacket::Message(OscMessage { addr, args });
        self.encode(sending, &message);
        if let OscPacket::Message(message) = message {
            self.addr = message.addr;
        }
        &self.out
    }

    /// `message` as `sending` says: alone, or the one control of a bundle.
    fn encode(&mut self, sending: Sending, message: &OscPacket) -> &[u8] {
        self.out.clear();
        match sending {
            Sending::Plain => {
                let Ok(_) = encoder::encode_into(message, &mut self.out);
            }
            Sending::Guarded(owner) => {
                if self.opening_for != Some(owner) {
                    self.open_for(owner);
                }
                self.out.extend_from_slice(&self.opening);
                push_element(&mut self.out, message);
            }
        }
        &self.out
    }

    fn open_for(&mut self, owner: Owner) {
        self.opening.clear();
        self.opening.extend_from_slice(&BUNDLE_HEAD);
        let pair = [owner.instance_epoch, owner.profile_generation];
        push_element(
            &mut self.opening,
            &OscPacket::Message(OscMessage {
                addr: osc_contract::CONTROL_GUARD.to_owned(),
                args: pair.map(OscType::Int).to_vec(),
            }),
        );
        self.opening_for = Some(owner);
    }
}

/// A message as a bundle holds it: its size, then its bytes.
fn push_element(out: &mut Vec<u8>, message: &OscPacket) {
    let Ok(_) = encoder::encode_into_tcp(message, out);
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAIN: &str = osc_contract::CONTROL_GAIN;

    fn owner(instance_epoch: i32, profile_generation: i32) -> Owner {
        Owner {
            instance_epoch,
            profile_generation,
        }
    }

    fn live() -> Live {
        Live::new(crate::model::app_state::AppState::new(Vec::new()))
    }

    fn profiles(epoch: i64, generation: u64) -> String {
        format!(r#"{{"active":"A","generation":{generation},"instance_epoch":{epoch}}}"#)
    }

    /// Every pair of what a command was issued under and what is there now.
    #[test]
    fn a_command_goes_to_the_renderer_it_was_issued_for_or_nowhere() {
        use Issued::{Guarded, Plain, Unknown};
        let (a, b) = (owner(1, 1), owner(2, 1));
        for (issued, now, expected) in [
            (Unknown, Unknown, None),
            (Unknown, Plain, None),
            (Unknown, Guarded(a), None),
            (Plain, Unknown, None),
            (Plain, Plain, Some(Sending::Plain)),
            (Plain, Guarded(a), None),
            // The engine tells: never for the newer owner.
            (Guarded(a), Unknown, Some(Sending::Guarded(a))),
            (Guarded(a), Guarded(a), Some(Sending::Guarded(a))),
            (Guarded(a), Guarded(b), Some(Sending::Guarded(a))),
            // It would ignore the bundle in silence.
            (Guarded(a), Plain, None),
        ] {
            assert_eq!(route(issued, now, GAIN), expected, "{issued:?} {now:?}");
            // Whatever the renderer is, `quit` stops it.
            let quit = route(issued, now, osc_contract::CONTROL_QUIT);
            assert_eq!(quit, Some(Sending::Plain));
        }
    }

    /// The gate is the contract's revision, not a copy of its number.
    #[test]
    fn a_renderer_is_known_once_it_has_said_what_a_command_needs() {
        let since = osc_contract::GUARD_SINCE_REVISION;
        let mut said = Said::default();
        assert_eq!(said.issued(), Issued::Unknown);
        said.capabilities(Some(since));
        assert_eq!(said.issued(), Issued::Unknown, "its pair is still to come");
        said.profiles(&profiles(-5, u64::from(u32::MAX)));
        assert_eq!(said.issued(), Issued::Guarded(owner(-5, -1)));
        assert_eq!(said.shown.issued(), said.issued());

        let mut next = said.of_next_renderer();
        assert_eq!(said.shown.issued(), Issued::Unknown, "in the same place");
        next.capabilities(Some(since - 1));
        assert_eq!(said.shown.issued(), Issued::Plain);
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
    fn after_a_lost_link_a_renderer_has_to_say_again_what_it_is() {
        let mut said = Said::default();
        for revision in [0, osc_contract::GUARD_SINCE_REVISION] {
            said.capabilities(Some(revision));
            said.profiles(&profiles(1, 1));
            assert_ne!(said.shown.issued(), Issued::Unknown);
            assert!(said.link_lost());
            assert_eq!(said.shown.issued(), Issued::Unknown);
            assert!(!said.link_lost(), "once");
            // Whether or not a command was sent in between.
            assert!(said.first_unsent() && !said.first_unsent());
            said.capabilities(Some(revision));
            assert!(!said.first_unsent(), "given before, looked at after");
            assert!(said.link_lost() && said.first_unsent());
        }
        assert!(said.profiles(&profiles(2, 1)), "another instance");
    }

    /// A pass that began before the renderer was replaced takes nothing for
    /// sent after, though it still has the one before in hand.
    #[test]
    fn pinned_work_sees_that_the_renderer_was_lost() {
        let mut live = live();
        live.said.capabilities(Some(0));
        let (tx, _rx) = control_queue(&live);
        tx.pinned(|| {
            assert!(tx.renderer_known());
            live.said = live.said.of_next_renderer();
            assert!(!tx.renderer_known());
            assert_eq!(tx.issued(), Issued::Plain);
        });
    }

    /// What is received while the work goes on does not make its commands
    /// newer than what they were decided on.
    #[test]
    fn pinned_work_is_issued_under_what_it_began_with() {
        let mut live = live();
        live.said
            .capabilities(Some(osc_contract::GUARD_SINCE_REVISION));
        live.said.profiles(&profiles(1, 1));
        let (tx, rx) = control_queue(&live);
        let send = || {
            tx.send(Control::SetMetering { enabled: true }).unwrap();
            rx.next().unwrap().issued
        };
        tx.pinned(|| {
            live.said.profiles(&profiles(1, 2));
            assert_eq!(send(), Issued::Guarded(owner(1, 1)));
            tx.pinned(|| assert_eq!(send(), Issued::Guarded(owner(1, 1)), "nested"));
            assert_eq!(send(), Issued::Guarded(owner(1, 1)), "and after it");
        });
        assert_eq!(send(), Issued::Guarded(owner(1, 2)));
    }

    /// The bytes `rosc` gives for the same bundle, from buffers that are kept:
    /// a drag allocates nothing for its guard.
    #[test]
    fn a_guarded_command_is_a_bundle_encoded_in_place() {
        let message = |value: f32| {
            OscPacket::Message(OscMessage {
                addr: GAIN.into(),
                args: vec![OscType::Float(value), OscType::String("odd".into())],
            })
        };
        let bundle = |owner: Owner, value: f32| {
            encoder::encode(&OscPacket::Bundle(rosc::OscBundle {
                timetag: rosc::OscTime {
                    seconds: 0,
                    fractional: 1,
                },
                content: vec![
                    OscPacket::Message(OscMessage {
                        addr: osc_contract::CONTROL_GUARD.into(),
                        args: vec![
                            OscType::Int(owner.instance_epoch),
                            OscType::Int(owner.profile_generation),
                        ],
                    }),
                    message(value),
                ],
            }))
            .unwrap()
        };
        let mut encoder = Encoder::default();
        let (a, b) = (owner(7, -1), owner(7, 0));
        assert_eq!(
            encoder.encode(Sending::Guarded(a), &message(0.0)),
            bundle(a, 0.0)
        );
        let kept = (encoder.out.as_ptr(), encoder.opening.as_ptr());
        for value in 1..100 {
            let value = value as f32;
            assert_eq!(
                encoder.encode(Sending::Guarded(a), &message(value)),
                bundle(a, value)
            );
            assert_eq!(kept, (encoder.out.as_ptr(), encoder.opening.as_ptr()));
        }
        assert_eq!(
            encoder.encode(Sending::Guarded(b), &message(0.5)),
            bundle(b, 0.5)
        );
        assert_eq!(
            encoder.encode(Sending::Plain, &message(0.5)),
            encoder::encode(&message(0.5)).unwrap()
        );
    }

    /// Whatever was sent before, and with no more than that room.
    #[test]
    fn an_address_is_encoded_from_a_buffer_that_is_kept() {
        let mut encoder = Encoder::default();
        let args = || vec![OscType::Float(0.5)];
        encoder.encode_message(Sending::Plain, osc_contract::CONTROL_CONFIG_LAYOUT, args());
        assert_eq!(encoder.addr, osc_contract::CONTROL_CONFIG_LAYOUT);
        let kept = encoder.addr.as_ptr();
        for address in [GAIN, "/a", "", osc_contract::CONTROL_QUIT] {
            let message = OscPacket::Message(OscMessage {
                addr: address.to_owned(),
                args: args(),
            });
            for sending in [Sending::Plain, Sending::Guarded(owner(7, -1))] {
                let expected = Encoder::default().encode(sending, &message).to_vec();
                assert_eq!(encoder.encode_message(sending, address, args()), expected);
            }
            assert_eq!(encoder.addr.as_ptr(), kept, "{address}");
        }
    }
}
