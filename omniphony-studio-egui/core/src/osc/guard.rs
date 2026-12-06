//! Guarded sends: every command says which renderer it was issued for.
//!
//! A command is issued against what the Studio shows: one engine instance,
//! one profile. Between that and the engine applying it, the Studio can
//! reconnect to another renderer, another instance can take the port, or
//! another client can switch profile. From contract revision 12 the engine
//! checks it: a client sends its controls in an OSC bundle opened by
//! `/omniphony/control/guard [instance_epoch, profile_generation]`, the pair
//! of the `/state/profiles` it validated against, and the engine applies the
//! bundle only while both are current.
//!
//! The invariant kept here: a command carries the owner it was **issued**
//! under, whatever happens before it is sent.
//!
//! - The listener publishes what a command issued now is issued under
//!   ([`IssueCell`]), from the model, in the critical section that changes
//!   the model: a frame that holds the listener's gate stamps with the owner
//!   of the picture it drew.
//! - [`ControlTx::send`], the one way into the control queue, stamps each
//!   command with it ([`Issued`]). A command queued behind a reconnection
//!   keeps the stamp of before.
//! - The listener, the one encoder, sends a stamped command as a guarded
//!   bundle and never as a plain message ([`Bundler`]).
//!
//! One command is outside all of it: `quit` ([`unstamped`]). It is for the
//! renderer connected to, whichever it is and whatever it has said, and the
//! exit paths count on it within their grace period. It leaves plain and
//! alone, in its turn at the listener's next pass: never guarded, never
//! held, never in a group, and sent even in another connection than the
//! one it was issued in.
//!
//! Also outside: what ends an operation on the renderer being left, queued
//! just before the reconnection to another or as the application exits
//! ([`ControlTx::parting`],
//! [`Issued::Parting`]): a test's stop, a transfer given up. Nothing can be
//! told to that renderer afterwards, so these leave plain to it, in their
//! turn, held for nothing. Unlike a quit they are for that renderer only:
//! behind a reconnection they are dropped, as any command.
//!
//! An engine older than revision 12 feeds every bundle to head tracking and
//! applies none of its controls: it is sent plain messages, as before, and
//! the window stays open there.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SendError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use rosc::{OscMessage, OscPacket, OscType, encoder};

use super::Control;

/// The contract revision from which the engine checks guarded bundles.
pub const GUARD_REVISION: u32 = 12;

// The engine side of revision 12 is not in this branch's contract crate yet:
// once it is, these two are `osc_contract::CONTROL_GUARD` and
// `osc_contract::CONTROL_ERROR_STALE_DESTINATION`.
/// The first message of a guarded bundle.
pub(crate) const CONTROL_GUARD: &str = "/omniphony/control/guard";
/// The `/state/control_error` code of a guarded bundle refused because its
/// owner is no longer current.
pub(crate) const ERROR_STALE_DESTINATION: &str = "stale_destination";

/// What a guarded bundle is validated for: the pair of one `/state/profiles`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    /// The engine instance (also the heartbeat acknowledgement's epoch).
    pub instance_epoch: i32,
    /// The profile generation: a u32 count that wraps, carried as the same
    /// 32 bits in an OSC int. Compared for equality only.
    pub profile_generation: i32,
}

impl Owner {
    /// The pair of a `/state/profiles` document, when it carries one (an
    /// engine of revision 12 or later).
    pub(crate) fn from_profiles_json(value: &str) -> Option<Self> {
        let doc: serde_json::Value = serde_json::from_str(value).ok()?;
        let epoch = doc.get("instance_epoch")?.as_i64()?;
        let generation = doc.get("generation")?.as_i64()?;
        Some(Self {
            instance_epoch: i32::try_from(epoch).ok()?,
            profile_generation: u32::try_from(generation).ok()? as i32,
        })
    }
}

/// What a command is issued under.
///
/// `session` counts the models this Studio made anew (at a reconnection,
/// or when another engine instance answered): what an engine that checks
/// no guard cannot be asked to tell apart, the Studio tells apart itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Issued {
    /// An engine that checks guards, and the owner shown when the command
    /// was issued: sent as a guarded bundle, never plain.
    Guarded(Owner),
    /// An engine older than revision 12: sent plain, to that session only.
    Plain { session: u32 },
    /// What answers has not said yet what it is, or which owner a guard
    /// would name (a model made anew, whose registration's capabilities
    /// and profile state are not both in): nothing of it is shown. Held
    /// until it has said, then sent as that says, to that session only.
    Unknown { session: u32 },
    /// The end of an operation on the renderer being left, queued just
    /// before the reconnection to another or as the application exits
    /// ([`ControlTx::parting`]): sent
    /// plain to the renderer still connected to, whatever it has said, and
    /// never held. It only stops something, on any engine.
    Parting,
}

impl Default for Issued {
    fn default() -> Self {
        Self::Unknown { session: 0 }
    }
}

/// What a command issued now is issued under, and the session of the model
/// shown. Written by the listener with the model, read at every send.
#[derive(Debug, Default)]
pub struct IssueCell(Mutex<(Issued, u32, bool)>);

impl IssueCell {
    pub fn get(&self) -> Issued {
        self.0.lock().unwrap().0
    }

    /// The same, with the session of the model shown, and whether what
    /// answers has said what it speaks in the registration in course.
    pub(crate) fn now(&self) -> (Issued, u32, bool) {
        *self.0.lock().unwrap()
    }

    /// As [`Self::publish`], by a renderer that has said what it speaks.
    #[cfg(test)]
    pub(crate) fn set(&self, issued: Issued, session: u32) {
        self.publish(issued, session, true);
    }

    pub(crate) fn publish(&self, issued: Issued, session: u32, said: bool) {
        *self.0.lock().unwrap() = (issued, session, said);
    }
}

/// A command in the control queue, with what it was issued under.
#[derive(Debug, Clone)]
pub struct Queued {
    pub issued: Issued,
    pub control: Control,
}

/// The commands of one thread being collected into a group.
struct Group {
    thread: ThreadId,
    depth: usize,
    /// [`Issued::Parting`]: nothing is collected, each command is queued
    /// as it comes.
    issued: Issued,
    messages: Vec<OscMessage>,
}

/// The way into the control queue: every command the Studio sends to the
/// renderer goes through [`Self::send`], which stamps it.
#[derive(Clone)]
pub struct ControlTx {
    tx: Sender<Queued>,
    issue: Arc<IssueCell>,
    groups: Arc<Mutex<Vec<Group>>>,
}

/// The listener's end of the control queue.
pub struct ControlRx {
    rx: Receiver<Queued>,
    /// A group taken apart by [`Self::try_recv`], not yet handed out.
    flat: RefCell<VecDeque<Control>>,
}

/// The control queue, stamping from `issue`.
pub fn control_channel(issue: Arc<IssueCell>) -> (ControlTx, ControlRx) {
    let (tx, rx) = mpsc::channel();
    (
        ControlTx {
            tx,
            issue,
            groups: Arc::default(),
        },
        ControlRx {
            rx,
            flat: RefCell::default(),
        },
    )
}

impl ControlTx {
    /// Queue `control`, issued under what is shown now. Inside
    /// [`Self::grouped`], on the thread that opened it, a message joins the
    /// group and anything else (a quit included: [`unstamped`]) is queued
    /// after what the group holds so far.
    pub fn send(&self, control: Control) -> Result<(), SendError<Control>> {
        let me = std::thread::current().id();
        let mut groups = self.groups.lock().unwrap();
        let Some(group) = groups.iter_mut().find(|group| group.thread == me) else {
            drop(groups);
            return self.queue(self.issue.get(), control);
        };
        if group.issued == Issued::Parting {
            drop(groups);
            return self.queue(Issued::Parting, control);
        }
        match control {
            // (A quit is not of the group: it leaves alone, after what
            // the group holds so far, as anything that is not a message.)
            Control::Send { address, args } if !unstamped(&address) => {
                group.messages.push(OscMessage {
                    addr: address,
                    args,
                });
                Ok(())
            }
            other => {
                // In order: what the group holds so far goes first.
                let issued = group.issued;
                let before = std::mem::take(&mut group.messages);
                drop(groups);
                self.queue_group(issued, before);
                self.queue(issued, other)
            }
        }
    }

    /// What a command issued now is issued under: for a transfer that
    /// outlives the moment it was asked for ([`Self::send_as`]). Not to be
    /// kept from inside [`Self::parting`], where it is `Parting`: nothing
    /// that goes on is begun there.
    pub fn issued(&self) -> Issued {
        let me = std::thread::current().id();
        let groups = self.groups.lock().unwrap();
        match groups.iter().find(|group| group.thread == me) {
            Some(group) => group.issued,
            None => self.issue.get(),
        }
    }

    /// Queue `control` as issued under `issued`, taken earlier with
    /// [`Self::issued`]: the later parts of a transfer are for the renderer
    /// and profile its first part was for. Inside a group of this thread,
    /// what the group holds so far goes first, in order.
    pub fn send_as(&self, issued: Issued, control: Control) -> Result<(), SendError<Control>> {
        let me = std::thread::current().id();
        let before = {
            let mut groups = self.groups.lock().unwrap();
            groups
                .iter_mut()
                .find(|group| group.thread == me)
                .map(|group| (group.issued, std::mem::take(&mut group.messages)))
        };
        if let Some((group_issued, messages)) = before {
            self.queue_group(group_issued, messages);
        }
        self.queue(issued, control)
    }

    /// Run `work`; the messages it queues from this thread leave as one
    /// group, issued under what was shown when the group opened: toward an
    /// engine that checks guards, one bundle, refused whole when its owner
    /// is stale, unless the contract or the size of a packet makes the
    /// listener split it (see [`Bundler::send`]: each part is then guarded
    /// for the same owner). Toward an older engine, its messages in order.
    /// Nested, it is the same group. What the group still holds is not
    /// queued if `work` panics. A quit sent inside it is not of the group
    /// ([`unstamped`]): it cuts the group in two, each part guarded apart.
    pub fn grouped<R>(&self, work: impl FnOnce() -> R) -> R {
        struct Close<'a>(&'a ControlTx);
        impl Drop for Close<'_> {
            fn drop(&mut self) {
                self.0.close_group();
            }
        }
        let me = std::thread::current().id();
        {
            let mut groups = self.groups.lock().unwrap();
            match groups.iter_mut().find(|group| group.thread == me) {
                Some(group) => group.depth += 1,
                None => groups.push(Group {
                    thread: me,
                    depth: 1,
                    issued: self.issue.get(),
                    messages: Vec::new(),
                }),
            }
        }
        let _close = Close(self);
        work()
    }

    /// Run `work`; what it queues from this thread ends an operation on
    /// the renderer being left ([`Issued::Parting`]): each command is
    /// queued as it comes, alone, and leaves plain to the renderer still
    /// connected to. For the caller that queues the reconnection right
    /// after or that ends the application, and for commands that only
    /// stop something. What the listener
    /// still holds when one comes is given up: it was for that renderer,
    /// and is not to follow the stop. A group opened
    /// inside it is of it; inside a group it changes nothing (the group
    /// was issued for what it validated).
    pub fn parting<R>(&self, work: impl FnOnce() -> R) -> R {
        struct Close<'a>(&'a ControlTx);
        impl Drop for Close<'_> {
            fn drop(&mut self) {
                self.0.close_group();
            }
        }
        let me = std::thread::current().id();
        {
            let mut groups = self.groups.lock().unwrap();
            match groups.iter_mut().find(|group| group.thread == me) {
                Some(group) => group.depth += 1,
                None => groups.push(Group {
                    thread: me,
                    depth: 1,
                    issued: Issued::Parting,
                    messages: Vec::new(),
                }),
            }
        }
        let _close = Close(self);
        work()
    }

    fn close_group(&self) {
        let me = std::thread::current().id();
        let group = {
            let mut groups = self.groups.lock().unwrap();
            let Some(at) = groups.iter().position(|group| group.thread == me) else {
                return;
            };
            groups[at].depth -= 1;
            if groups[at].depth > 0 {
                return;
            }
            groups.swap_remove(at)
        };
        if !std::thread::panicking() {
            self.queue_group(group.issued, group.messages);
        }
    }

    fn queue_group(&self, issued: Issued, mut messages: Vec<OscMessage>) {
        let control = match messages.len() {
            0 => return,
            1 => {
                let OscMessage { addr, args } = messages.remove(0);
                Control::Send {
                    address: addr,
                    args,
                }
            }
            _ => Control::SendGroup { messages },
        };
        let _ = self.queue(issued, control);
    }

    fn queue(&self, issued: Issued, control: Control) -> Result<(), SendError<Control>> {
        self.tx
            .send(Queued { issued, control })
            .map_err(|SendError(queued)| SendError(queued.control))
    }
}

impl ControlRx {
    /// The next command with its stamp, a group whole: what the listener
    /// reads.
    pub fn try_recv_queued(&self) -> Result<Queued, TryRecvError> {
        self.rx.try_recv()
    }

    /// The next command, without its stamp and a group taken apart into its
    /// messages: for whoever looks at what was asked for, not at how it
    /// leaves.
    pub fn try_recv(&self) -> Result<Control, TryRecvError> {
        if let Some(control) = self.flat.borrow_mut().pop_front() {
            return Ok(control);
        }
        let queued = self.rx.try_recv()?;
        Ok(self.flatten(queued.control))
    }

    /// As [`Self::try_recv`], waiting up to `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Control, RecvTimeoutError> {
        if let Some(control) = self.flat.borrow_mut().pop_front() {
            return Ok(control);
        }
        let queued = self.rx.recv_timeout(timeout)?;
        Ok(self.flatten(queued.control))
    }

    /// What is queued now, as [`Self::try_recv`] gives it.
    pub fn try_iter(&self) -> impl Iterator<Item = Control> + '_ {
        std::iter::from_fn(|| self.try_recv().ok())
    }

    fn flatten(&self, control: Control) -> Control {
        let Control::SendGroup { messages } = control else {
            return control;
        };
        let mut flat = self.flat.borrow_mut();
        flat.extend(
            messages
                .into_iter()
                .map(|OscMessage { addr, args }| Control::Send {
                    address: addr,
                    args,
                }),
        );
        // A group is never queued empty.
        flat.pop_front().expect("a group holds messages")
    }
}

/// A control a guarded bundle may carry, as the engine has it: one its
/// dispatch thread applies as a control. The rest (a state refresh, a
/// measurement request, the session's own addresses) is refused in a bundle,
/// and sent plain.
pub(crate) fn guardable(address: &str) -> bool {
    address.starts_with("/omniphony/control/")
        && address != CONTROL_GUARD
        && !unstamped(address)
        && address != crate::osc_contract::CONTROL_STATE_REFRESH
        && address != crate::osc_contract::CONTROL_MEASUREMENT
}

/// The one address no stamp decides: `quit`. (What [`ControlTx::parting`]
/// queues is outside the stamps too, by how it is queued, not by address.) A renderer told to quit is the
/// one connected to, whichever it is; the exit paths wait a short grace
/// period for it and then kill. The listener sends it at once and plain,
/// whatever it was issued under and whatever what answers has said
/// (`send_queued`), [`ControlTx::send`] keeps it out of a group, and the
/// encoder never puts it in a bundle ([`guardable`]).
///
/// A quit is only ever a lone `Control::Send`: that is the shape the
/// listener exempts. Nothing sends one counted, and a group built by hand
/// around one would be routed as a group, the quit with it.
pub(crate) fn unstamped(address: &str) -> bool {
    address == crate::osc_contract::CONTROL_QUIT
}

/// A control after which what the guard validated may no longer hold, as
/// the engine has it: it may only be a bundle's last, so a bundle ends with
/// it. (`quit` is in the engine's list and kept here to mirror it; this
/// client never puts one in a bundle: [`unstamped`].)
pub(crate) fn ends_what_is_guarded(address: &str) -> bool {
    use crate::osc_contract as c;
    [
        c::CONTROL_PROFILE_SWITCH,
        c::CONTROL_PROFILE_CREATE,
        c::CONTROL_PROFILE_DELETE,
        c::CONTROL_PROFILE_RENAME,
        c::CONTROL_RELOAD_CONFIG,
        c::CONTROL_SAVE_CONFIG,
        c::CONTROL_RESTART,
        c::CONTROL_QUIT,
        c::CONTROL_YIELD_PORT,
        c::CONTROL_RESUME,
    ]
    .contains(&address)
}

/// How a stamped command leaves, given what the listener knows now of the
/// renderer registered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// In guarded bundles for this owner.
    Guarded(Owner),
    Plain,
    /// Kept until what answers has said what it is.
    Held,
    /// Not sent: the renderer now registered with is known to be another
    /// one than the command was issued for, and cannot be asked to check.
    Dropped,
}

/// How a command issued under `issued` leaves when `now` is what a command
/// would be issued under at the send, `session` the model's, and `said`
/// whether what answers has said what it speaks in this registration.
///
/// Nothing leaves before it has: a registration that ended, or a
/// connection being made, may be answered by any engine, and one older
/// than revision 12 would feed a bundle to head tracking. (But a quit,
/// which is not routed at all: [`unstamped`]; and a parting command.)
///
/// - Parting: plain, always, to the renderer connected to.
/// - Guarded: as a bundle for its owner, to whatever engine checks guards;
///   it checks. Not sent to an engine older than revision 12: never plain.
/// - Plain (issued for an older engine): plain, while that same session's
///   engine is the one shown. Not sent to another session, nor to an
///   engine that checks guards: both are other engines.
/// - Unknown (issued with nothing shown): held until what answers in that
///   session has said what it is, then guarded for the owner it shows, or
///   plain to an older engine. Never plain to an engine that has not said
///   it is older. Not sent to another session.
pub(crate) fn route(issued: Issued, now: Issued, session: u32, said: bool) -> Route {
    if !said && issued != Issued::Parting {
        return Route::Held;
    }
    match (issued, now) {
        (Issued::Parting, _) => Route::Plain,
        (Issued::Guarded(_), Issued::Plain { .. }) => Route::Dropped,
        (Issued::Guarded(owner), _) => Route::Guarded(owner),
        (
            Issued::Plain {
                session: for_session,
            },
            Issued::Plain { .. },
        ) if for_session == session => Route::Plain,
        (Issued::Plain { .. }, _) => Route::Dropped,
        (
            Issued::Unknown {
                session: for_session,
            },
            _,
        ) if for_session != session => Route::Dropped,
        (Issued::Unknown { .. }, Issued::Guarded(owner)) => Route::Guarded(owner),
        (Issued::Unknown { .. }, Issued::Plain { .. }) => Route::Plain,
        // (What is shown is never `Parting`: it is not the model's.)
        (Issued::Unknown { .. }, Issued::Unknown { .. } | Issued::Parting) => Route::Held,
    }
}

/// A control addressed to the engine instance, whatever its profile: its
/// guard names the instance it was issued for, with the profile generation
/// that instance is known to have at the send. A restart is not refused
/// because a profile was renamed since the button was drawn; it is still
/// refused by another instance. (A quit carries no guard at all:
/// [`unstamped`].)
pub(crate) fn instance_scoped(address: &str) -> bool {
    address == crate::osc_contract::CONTROL_RESTART
}

/// The stamp `address` leaves with: its own, or for an
/// [`instance_scoped`] control the generation `now` shows of the same
/// instance.
pub(crate) fn stamp_for(address: &str, issued: Issued, now: Issued) -> Issued {
    match (issued, now) {
        (Issued::Guarded(for_owner), Issued::Guarded(shown))
            if for_owner.instance_epoch == shown.instance_epoch && instance_scoped(address) =>
        {
            now
        }
        _ => issued,
    }
}

/// `#bundle`, then the timetag that means "at once": the engine refuses a
/// guarded bundle dated in its future.
const BUNDLE_HEAD: [u8; 16] = *b"#bundle\0\0\0\0\0\0\0\0\x01";

/// Encodes guarded bundles into one buffer it keeps: once it has grown, a
/// guarded send allocates nothing.
#[derive(Default)]
pub(crate) struct Bundler {
    out: Vec<u8>,
    /// The bundle's head and guard element, for the owner last sent for.
    opening: Vec<u8>,
    opening_for: Option<Owner>,
}

impl Bundler {
    /// Send `messages`, in order, guarded for `owner`: as few bundles as
    /// the contract and `limit` (the largest packet the link takes) allow,
    /// each handed to `emit`. One bundle, unless:
    ///
    /// - a control ends what the guard validated: its bundle ends with it,
    ///   and what follows is guarded apart (and refused, if the control
    ///   moved the generation: it was for the profile of before);
    /// - an address cannot be guarded: it is sent plain, between bundles;
    /// - the bundle would pass `limit`: it is cut before the message that
    ///   would not fit. A message that does not fit alone is sent alone,
    ///   as it would be plain.
    pub(crate) fn send(
        &mut self,
        owner: Owner,
        messages: impl IntoIterator<Item = OscMessage>,
        limit: usize,
        mut emit: impl FnMut(&[u8]),
    ) {
        let mut held = 0usize;
        for message in messages {
            let guarded = guardable(&message.addr);
            let ends = ends_what_is_guarded(&message.addr);
            let packet = OscPacket::Message(message);
            if !guarded {
                if held > 0 {
                    emit(&self.out);
                    held = 0;
                }
                self.out.clear();
                if self.encode(&packet) {
                    emit(&self.out);
                }
                continue;
            }
            if held == 0 {
                self.open(owner);
            }
            let before = self.out.len();
            if !self.element(&packet) {
                self.out.truncate(before);
                continue;
            }
            if held > 0 && self.out.len() > limit {
                // Does not fit with the others: they go, and it opens the
                // next bundle.
                self.out.truncate(before);
                emit(&self.out);
                self.open(owner);
                if !self.element(&packet) {
                    held = 0;
                    continue;
                }
                held = 0;
            }
            held += 1;
            if ends {
                emit(&self.out);
                held = 0;
            }
        }
        if held > 0 {
            emit(&self.out);
        }
    }

    /// Start a bundle for `owner`: its head and its guard.
    fn open(&mut self, owner: Owner) {
        if self.opening_for != Some(owner) {
            self.opening.clear();
            self.opening.extend_from_slice(&BUNDLE_HEAD);
            let guard = OscPacket::Message(OscMessage {
                addr: CONTROL_GUARD.to_owned(),
                args: vec![
                    OscType::Int(owner.instance_epoch),
                    OscType::Int(owner.profile_generation),
                ],
            });
            std::mem::swap(&mut self.out, &mut self.opening);
            let encoded = self.element(&guard);
            std::mem::swap(&mut self.out, &mut self.opening);
            debug_assert!(encoded, "two ints always encode");
            self.opening_for = Some(owner);
        }
        self.out.clear();
        self.out.extend_from_slice(&self.opening);
    }

    /// Append `packet` as a bundle element: its size, then its bytes.
    fn element(&mut self, packet: &OscPacket) -> bool {
        let at = self.out.len();
        self.out.extend_from_slice(&[0; 4]);
        if !self.encode(packet) {
            self.out.truncate(at);
            return false;
        }
        let Ok(size) = u32::try_from(self.out.len() - at - 4) else {
            self.out.truncate(at);
            return false;
        };
        self.out[at..at + 4].copy_from_slice(&size.to_be_bytes());
        true
    }

    /// Append `packet`'s encoding; false (and said) when it has none.
    fn encode(&mut self, packet: &OscPacket) -> bool {
        match encoder::encode_into(packet, &mut self.out) {
            Ok(_) => true,
            Err(e) => {
                log::warn!("[osc] a control could not be encoded: {e:?}");
                false
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rosc::{OscBundle, OscTime, decoder};

    pub(crate) const A: Owner = Owner {
        instance_epoch: 7,
        profile_generation: 3,
    };
    pub(crate) const B: Owner = Owner {
        instance_epoch: 7,
        profile_generation: 4,
    };

    fn message(addr: &str, args: Vec<OscType>) -> OscMessage {
        OscMessage {
            addr: addr.into(),
            args,
        }
    }

    fn edit(value: f32) -> OscMessage {
        message(
            crate::osc_contract::CONTROL_ROOM_RATIO_REAR,
            vec![OscType::Float(value)],
        )
    }

    fn send(owner: Owner, messages: Vec<OscMessage>, limit: usize) -> Vec<OscPacket> {
        let mut out = Vec::new();
        Bundler::default().send(owner, messages, limit, |bytes| {
            let (rest, packet) = decoder::decode_udp(bytes).unwrap();
            assert!(rest.is_empty(), "a packet decodes whole");
            out.push(packet);
        });
        out
    }

    /// What the engine of revision 12 requires of a guarded bundle before
    /// it compares the guard (`orender_engine`'s `osc::guard::check`),
    /// rule for rule: the immediate timetag, the guard first with its two
    /// ints, then controls only, none of them a guard, a state refresh or a
    /// measurement request, no nested bundle, and nothing after a control
    /// that ends what the guard validated. Returns the guard's pair and the
    /// guarded addresses.
    pub(crate) fn well_formed(bundle: &OscBundle) -> (Owner, Vec<String>) {
        assert_eq!(
            bundle.timetag,
            OscTime {
                seconds: 0,
                fractional: 1
            },
            "applied on receipt"
        );
        let Some(OscPacket::Message(guard)) = bundle.content.first() else {
            panic!("a guarded bundle starts with its guard");
        };
        assert_eq!(guard.addr, "/omniphony/control/guard");
        let [OscType::Int(epoch), OscType::Int(generation)] = guard.args[..] else {
            panic!("the guard takes two ints: {:?}", guard.args);
        };
        let controls = &bundle.content[1..];
        let mut addresses = Vec::new();
        for (i, packet) in controls.iter().enumerate() {
            let OscPacket::Message(control) = packet else {
                panic!("a guarded bundle does not nest bundles");
            };
            let addr = control.addr.as_str();
            assert!(
                addr.starts_with("/omniphony/control/")
                    && addr != "/omniphony/control/guard"
                    && addr != "/omniphony/control/state/refresh"
                    && addr != "/omniphony/control/measurement",
                "{addr} cannot be guarded"
            );
            assert!(
                !ends_what_is_guarded(addr) || i + 1 == controls.len(),
                "{addr} may only be last"
            );
            addresses.push(addr.to_owned());
        }
        (
            Owner {
                instance_epoch: epoch,
                profile_generation: generation,
            },
            addresses,
        )
    }

    pub(crate) fn as_bundle(packet: &OscPacket) -> &OscBundle {
        match packet {
            OscPacket::Bundle(bundle) => bundle,
            OscPacket::Message(m) => panic!("{} left plain", m.addr),
        }
    }

    /// The mirrored constants are the contract's: the two lists the engine
    /// keeps (#928, `osc/guard.rs`) name these addresses.
    #[test]
    fn the_guard_rules_name_the_contract() {
        use crate::osc_contract as c;
        assert!(guardable(c::CONTROL_ROOM_RATIO_REAR));
        assert!(guardable(c::CONTROL_PROFILE_SWITCH));
        assert!(!guardable(CONTROL_GUARD));
        assert!(!guardable(c::CONTROL_STATE_REFRESH));
        assert!(!guardable(c::CONTROL_MEASUREMENT));
        assert!(!guardable(c::REGISTER));
        assert!(!guardable(c::HEARTBEAT));
        // Quit is outside the guard altogether; restart is not.
        assert!(unstamped(c::CONTROL_QUIT) && !guardable(c::CONTROL_QUIT));
        assert!(!unstamped(c::CONTROL_RESTART) && guardable(c::CONTROL_RESTART));
        assert!(ends_what_is_guarded(c::CONTROL_SAVE_CONFIG));
        assert!(!ends_what_is_guarded(c::CONTROL_ROOM_RATIO_REAR));
    }

    /// One message, one bundle: the guard's pair, then the message as it
    /// was given. The bytes are the encoder's own for the same bundle.
    #[test]
    fn a_guarded_message_is_a_bundle_opened_by_its_guard() {
        let sent = send(A, vec![edit(2.0)], 65_507);
        assert_eq!(sent.len(), 1);
        let bundle = as_bundle(&sent[0]);
        let (owner, addresses) = well_formed(bundle);
        assert_eq!(owner, A);
        assert_eq!(addresses, [crate::osc_contract::CONTROL_ROOM_RATIO_REAR]);
        assert_eq!(bundle.content[1], OscPacket::Message(edit(2.0)));

        let reference = encoder::encode(&OscPacket::Bundle(OscBundle {
            timetag: OscTime {
                seconds: 0,
                fractional: 1,
            },
            content: vec![
                OscPacket::Message(message(
                    CONTROL_GUARD,
                    vec![OscType::Int(7), OscType::Int(3)],
                )),
                OscPacket::Message(edit(2.0)),
            ],
        }))
        .unwrap();
        let mut bytes = Vec::new();
        Bundler::default().send(A, vec![edit(2.0)], 65_507, |b| bytes = b.to_vec());
        assert_eq!(bytes, reference);
    }

    /// A group is one bundle, in order; the buffer serves the next owner
    /// with that owner's guard.
    #[test]
    fn a_group_is_one_bundle_and_the_guard_follows_the_owner() {
        let mut bundler = Bundler::default();
        let mut sent = Vec::new();
        let mut emit = |bytes: &[u8]| {
            sent.push(decoder::decode_udp(bytes).unwrap().1);
        };
        bundler.send(A, vec![edit(1.0), edit(2.0), edit(3.0)], 65_507, &mut emit);
        bundler.send(B, vec![edit(4.0)], 65_507, &mut emit);
        bundler.send(A, vec![edit(5.0)], 65_507, &mut emit);
        assert_eq!(sent.len(), 3);
        let (owner, addresses) = well_formed(as_bundle(&sent[0]));
        assert_eq!((owner, addresses.len()), (A, 3));
        assert_eq!(
            as_bundle(&sent[0]).content[1..],
            [edit(1.0), edit(2.0), edit(3.0)].map(OscPacket::Message)
        );
        assert_eq!(well_formed(as_bundle(&sent[1])).0, B);
        assert_eq!(well_formed(as_bundle(&sent[2])).0, A);
    }

    /// A control that ends what the guard validated closes its bundle: what
    /// follows is guarded apart, for the same owner, so the engine refuses
    /// it once the generation has moved.
    #[test]
    fn a_bundle_ends_with_what_ends_its_guard() {
        use crate::osc_contract as c;
        let switch = message(c::CONTROL_PROFILE_SWITCH, vec![OscType::String("b".into())]);
        let save = message(c::CONTROL_SAVE_CONFIG, vec![]);
        let sent = send(
            A,
            vec![edit(1.0), switch, edit(2.0), save, edit(3.0)],
            65_507,
        );
        let shapes: Vec<(Owner, Vec<String>)> =
            sent.iter().map(|p| well_formed(as_bundle(p))).collect();
        assert!(shapes.iter().all(|(owner, _)| *owner == A));
        let addresses: Vec<&[String]> = shapes.iter().map(|(_, a)| a.as_slice()).collect();
        assert_eq!(
            addresses,
            [
                &[
                    c::CONTROL_ROOM_RATIO_REAR.to_owned(),
                    c::CONTROL_PROFILE_SWITCH.to_owned()
                ][..],
                &[
                    c::CONTROL_ROOM_RATIO_REAR.to_owned(),
                    c::CONTROL_SAVE_CONFIG.to_owned()
                ][..],
                &[c::CONTROL_ROOM_RATIO_REAR.to_owned()][..],
            ]
        );
    }

    /// What the engine refuses in a bundle leaves plain, in its place.
    #[test]
    fn what_cannot_be_guarded_is_sent_plain_between_bundles() {
        use crate::osc_contract as c;
        let refresh = message(c::CONTROL_STATE_REFRESH, vec![OscType::Int(9000)]);
        let sent = send(A, vec![edit(1.0), refresh.clone(), edit(2.0)], 65_507);
        assert_eq!(sent.len(), 3);
        assert_eq!(well_formed(as_bundle(&sent[0])).1.len(), 1);
        assert_eq!(sent[1], OscPacket::Message(refresh));
        assert_eq!(well_formed(as_bundle(&sent[2])).1.len(), 1);
    }

    /// A quit is never in a bundle, should a group ever hold one
    /// ([`ControlTx::send`] lets none in): the encoder sends it plain, in
    /// its place.
    #[test]
    fn a_quit_is_never_in_a_bundle() {
        use crate::osc_contract as c;
        let quit = message(c::CONTROL_QUIT, vec![]);
        let sent = send(A, vec![edit(1.0), quit.clone()], 65_507);
        assert_eq!(sent.len(), 2);
        assert_eq!(well_formed(as_bundle(&sent[0])).1.len(), 1);
        assert_eq!(sent[1], OscPacket::Message(quit.clone()));
        assert_eq!(
            send(A, vec![quit.clone()], 65_507),
            [OscPacket::Message(quit)]
        );
    }

    /// A group larger than a packet is cut between messages, each part with
    /// its guard; a message too large on its own still goes, alone.
    #[test]
    fn a_bundle_is_cut_at_the_packet_size() {
        let blob = |n: usize| {
            message(
                crate::osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK,
                vec![OscType::Int(0), OscType::Blob(vec![0; n])],
            )
        };
        let mut sizes = Vec::new();
        let mut counts = Vec::new();
        Bundler::default().send(
            A,
            vec![blob(400), blob(400), blob(400), blob(2000), blob(10)],
            1000,
            |bytes| {
                sizes.push(bytes.len());
                let (_, packet) = decoder::decode_udp(bytes).unwrap();
                let (owner, addresses) = well_formed(as_bundle(&packet));
                assert_eq!(owner, A);
                counts.push(addresses.len());
            },
        );
        assert_eq!(counts, [2, 1, 1, 1]);
        assert!(sizes[0] <= 1000 && sizes[1] <= 1000 && sizes[3] <= 1000);
        assert!(sizes[2] > 1000, "too large alone: sent alone");
    }

    /// The pair of `/state/profiles`: both, or none; the generation's 32
    /// bits as the int the guard carries.
    #[test]
    fn the_owner_is_the_pair_of_one_profiles_state() {
        let owner = |json: &str| Owner::from_profiles_json(json);
        assert_eq!(
            owner(r#"{"active":"a","names":["a"],"generation":3,"instance_epoch":7}"#),
            Some(A)
        );
        assert_eq!(
            owner(r#"{"active":"a","generation":4294967295,"instance_epoch":-5}"#),
            Some(Owner {
                instance_epoch: -5,
                profile_generation: -1
            })
        );
        assert_eq!(owner(r#"{"active":"a","names":["a"]}"#), None);
        assert_eq!(owner(r#"{"active":"a","generation":3}"#), None);
        assert_eq!(owner(r#"{"active":"a","instance_epoch":7}"#), None);
        assert_eq!(
            owner(r#"{"generation":4294967296,"instance_epoch":7}"#),
            None
        );
    }

    /// Guarded is never plain; what was issued with nothing shown waits for
    /// what answers to say what it is, and is never plain to an engine that
    /// has not said it is older; what is known to be for another engine or
    /// another session is not sent.
    #[test]
    fn a_stamp_decides_how_a_command_leaves() {
        use Issued::{Guarded, Plain, Unknown};
        let plain = |session| Plain { session };
        let unknown = |session| Unknown { session };
        // Guarded: for its owner, whatever is shown now.
        assert_eq!(route(Guarded(A), Guarded(B), 1, true), Route::Guarded(A));
        assert_eq!(route(Guarded(A), unknown(2), 2, true), Route::Guarded(A));
        assert_eq!(route(Guarded(A), plain(2), 2, true), Route::Dropped);
        // Plain: to its own session's older engine only.
        assert_eq!(route(plain(1), plain(1), 1, true), Route::Plain);
        assert_eq!(route(plain(1), plain(2), 2, true), Route::Dropped);
        assert_eq!(route(plain(1), unknown(2), 2, true), Route::Dropped);
        assert_eq!(route(plain(1), unknown(1), 1, true), Route::Dropped);
        assert_eq!(route(plain(1), Guarded(B), 1, true), Route::Dropped);
        // Unknown: held, then as what answers in its session says.
        assert_eq!(route(unknown(1), unknown(1), 1, true), Route::Held);
        // Nothing leaves before what answers has said what it speaks.
        for issued in [Guarded(A), plain(1), unknown(1)] {
            for now in [Guarded(A), plain(1), unknown(1)] {
                assert_eq!(route(issued, now, 1, false), Route::Held);
            }
        }
        assert_eq!(route(unknown(1), Guarded(B), 1, true), Route::Guarded(B));
        assert_eq!(route(unknown(1), plain(1), 1, true), Route::Plain);
        assert_eq!(route(unknown(1), unknown(2), 2, true), Route::Dropped);
        assert_eq!(route(unknown(1), Guarded(B), 2, true), Route::Dropped);
        assert_eq!(route(unknown(1), plain(2), 2, true), Route::Dropped);
    }

    /// A restart is for the instance: guarded with the generation that
    /// instance shows at the send. Anything else keeps its own, and so
    /// does a restart issued for another instance. A quit has no stamp to
    /// move: it is sent without one.
    #[test]
    fn a_restart_is_guarded_for_its_instance() {
        use crate::osc_contract as c;
        let other = Owner {
            instance_epoch: 8,
            profile_generation: 0,
        };
        let (a, b) = (Issued::Guarded(A), Issued::Guarded(B));
        assert_eq!(stamp_for(c::CONTROL_RESTART, a, b), b);
        assert_eq!(stamp_for(c::CONTROL_QUIT, a, b), a);
        assert_eq!(stamp_for(c::CONTROL_SAVE_CONFIG, a, b), a);
        assert_eq!(stamp_for(c::CONTROL_ROOM_RATIO_REAR, a, b), a);
        assert_eq!(stamp_for(c::CONTROL_RESTART, a, Issued::Guarded(other)), a);
        assert_eq!(
            stamp_for(c::CONTROL_RESTART, a, Issued::Plain { session: 1 }),
            a
        );
    }

    fn channel() -> (ControlTx, ControlRx, Arc<IssueCell>) {
        let issue = Arc::new(IssueCell::default());
        let (tx, rx) = control_channel(issue.clone());
        (tx, rx, issue)
    }

    fn control(value: f32) -> Control {
        let OscMessage { addr, args } = edit(value);
        Control::Send {
            address: addr,
            args,
        }
    }

    /// A command keeps what it was issued under, whatever is shown by the
    /// time it is read.
    #[test]
    fn a_command_is_stamped_when_it_is_queued() {
        let (tx, rx, issue) = channel();
        tx.send(control(1.0)).unwrap();
        issue.set(Issued::Guarded(A), 0);
        tx.send(control(2.0)).unwrap();
        issue.set(Issued::Guarded(B), 0);
        tx.send(control(3.0)).unwrap();
        issue.set(Issued::Plain { session: 0 }, 0);
        let stamps: Vec<Issued> =
            std::iter::from_fn(|| rx.try_recv_queued().ok().map(|queued| queued.issued)).collect();
        assert_eq!(
            stamps,
            [
                Issued::Unknown { session: 0 },
                Issued::Guarded(A),
                Issued::Guarded(B)
            ]
        );
    }

    /// A group is queued once, when it closes, under what was shown when it
    /// opened; another thread's commands do not join it; a control that is
    /// not a message keeps its place among the group's.
    #[test]
    fn a_group_is_queued_whole_under_the_owner_it_opened_with() {
        let (tx, rx, issue) = channel();
        issue.set(Issued::Guarded(A), 0);
        tx.grouped(|| {
            tx.send(control(1.0)).unwrap();
            assert!(rx.try_recv_queued().is_err(), "nothing leaves before");
            // Announced meanwhile: the group is still for A.
            issue.set(Issued::Guarded(B), 0);
            assert_eq!(tx.issued(), Issued::Guarded(A));
            std::thread::scope(|scope| {
                scope.spawn(|| tx.send(control(9.0)).unwrap());
            });
            tx.grouped(|| tx.send(control(2.0)).unwrap());
            tx.send(Control::RefreshState).unwrap();
            tx.send(control(3.0)).unwrap();
        });
        let queued: Vec<Queued> = std::iter::from_fn(|| rx.try_recv_queued().ok()).collect();
        let shape: Vec<(Issued, usize)> = queued
            .iter()
            .map(|queued| {
                let messages = match &queued.control {
                    Control::SendGroup { messages } => messages.len(),
                    Control::Send { .. } => 1,
                    _ => 0,
                };
                (queued.issued, messages)
            })
            .collect();
        assert_eq!(
            shape,
            [
                (Issued::Guarded(B), 1),
                (Issued::Guarded(A), 2),
                (Issued::Guarded(A), 0),
                (Issued::Guarded(A), 1),
            ]
        );
        assert_eq!(tx.issued(), Issued::Guarded(B));
    }

    /// A quit sent inside a group is not of the group: what the group
    /// holds so far is queued, then the quit alone, then the rest.
    #[test]
    fn a_quit_is_never_of_a_group() {
        use crate::osc_contract as c;
        let (tx, rx, issue) = channel();
        issue.set(Issued::Guarded(A), 0);
        tx.grouped(|| {
            tx.send(control(1.0)).unwrap();
            tx.send(control(2.0)).unwrap();
            tx.send(Control::Send {
                address: c::CONTROL_QUIT.into(),
                args: vec![],
            })
            .unwrap();
            tx.send(control(3.0)).unwrap();
        });
        let shape: Vec<Option<String>> = std::iter::from_fn(|| rx.try_recv_queued().ok())
            .map(|queued| match queued.control {
                Control::SendGroup { messages } => {
                    assert!(messages.iter().all(|m| !unstamped(&m.addr)));
                    assert_eq!(messages.len(), 2);
                    None
                }
                Control::Send { address, .. } => Some(address),
                other => panic!("a message or a group: {other:?}"),
            })
            .collect();
        assert_eq!(
            shape,
            [
                None,
                Some(c::CONTROL_QUIT.to_owned()),
                Some(c::CONTROL_ROOM_RATIO_REAR.to_owned()),
            ]
        );
    }

    /// What ends an operation on the renderer being left is queued as it
    /// comes, each alone, as parting: also from a group opened inside, and
    /// not from another thread. Afterwards commands are stamped as ever.
    /// It leaves plain whatever is shown and whatever was said.
    #[test]
    fn a_parting_command_is_queued_alone_and_leaves_plain() {
        let (tx, rx, issue) = channel();
        issue.set(Issued::Guarded(A), 0);
        tx.parting(|| {
            tx.send(control(1.0)).unwrap();
            let first = rx.try_recv_queued().expect("queued as it comes");
            assert_eq!(first.issued, Issued::Parting);
            assert_eq!(tx.issued(), Issued::Parting);
            std::thread::scope(|scope| {
                scope.spawn(|| tx.send(control(9.0)).unwrap());
            });
            tx.grouped(|| {
                tx.send(control(2.0)).unwrap();
                tx.send(control(3.0)).unwrap();
            });
        });
        tx.send(control(4.0)).unwrap();
        let stamps: Vec<Issued> = std::iter::from_fn(|| rx.try_recv_queued().ok())
            .map(|queued| {
                assert!(matches!(queued.control, Control::Send { .. }));
                queued.issued
            })
            .collect();
        assert_eq!(
            stamps,
            [
                Issued::Guarded(A),
                Issued::Parting,
                Issued::Parting,
                Issued::Guarded(A)
            ]
        );
        // Inside a group it changes nothing: the group is for its owner.
        tx.grouped(|| tx.parting(|| tx.send(control(5.0)).unwrap()));
        assert_eq!(rx.try_recv_queued().unwrap().issued, Issued::Guarded(A));

        for now in [
            Issued::Guarded(A),
            Issued::Plain { session: 1 },
            Issued::Unknown { session: 1 },
        ] {
            for said in [true, false] {
                assert_eq!(route(Issued::Parting, now, 1, said), Route::Plain);
            }
        }
    }

    /// A commit that panics queues nothing of its group, and leaves no
    /// group behind.
    #[test]
    fn a_group_that_panics_is_not_sent() {
        let (tx, rx, _) = channel();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tx.grouped(|| {
                tx.send(control(1.0)).unwrap();
                panic!("the commit failed");
            })
        }));
        assert!(result.is_err());
        assert!(rx.try_recv_queued().is_err());
        tx.send(control(2.0)).unwrap();
        assert!(matches!(
            rx.try_recv_queued().unwrap().control,
            Control::Send { .. }
        ));
    }

    /// Read without its stamps, a group is its messages, in order.
    #[test]
    fn a_group_reads_as_its_messages() {
        let (tx, rx, _) = channel();
        tx.grouped(|| {
            tx.send(control(1.0)).unwrap();
            tx.send(control(2.0)).unwrap();
        });
        tx.send(Control::RefreshState).unwrap();
        let read: Vec<Control> = rx.try_iter().collect();
        assert!(matches!(
            &read[..],
            [
                Control::Send { .. },
                Control::Send { .. },
                Control::RefreshState
            ]
        ));
    }
}
