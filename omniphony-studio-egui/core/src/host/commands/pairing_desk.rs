//! Pairing another machine with the engine on this one, from Studio (#1048):
//! what `orender pair` does in a terminal (`docs/remote-control.md`, part B).
//!
//! The engine Studio is connected to answers when it is on this machine
//! (`remote::target_on_this_machine`). Its answers are kept here, for the
//! engine that gave them: once Studio is connected to another engine, or
//! the same one restarted, they are dropped.
//!
//! The code `begin` answers is a one-time credential for ten minutes. It is
//! held in memory while it lasts, to show, and nowhere else: never logged,
//! never in the prefs or `config.yaml`, never in a file. It is dropped when
//! it expires, when the device it was for has paired, when it is withdrawn
//! or its name revoked, and when Studio connects to another engine. A
//! withdrawal sends it back to the engine that gave it, over loopback, to
//! name the code taken back.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::SharedState;
use crate::host::services::Tick;
use crate::osc::pairing_desk::{self as wire, Answer, Request};
pub use crate::osc::pairing_desk::{Client, Failure, ListenerOff};

/// What a paired client may do, the engine's three remote roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Viewer,
    Operator,
    Admin,
}

impl Role {
    pub const ALL: [Role; 3] = [Role::Viewer, Role::Operator, Role::Admin];

    /// The word the engine takes, and an i18n key's tail.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Operator => "operator",
            Role::Admin => "admin",
        }
    }
}

/// Which engine pairs: on Windows the service and a player's engine take the
/// control port in turn, and each keeps its own pairings (#1040).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineKind {
    /// The renderer run by the operating system's service manager.
    Service,
    /// The engine a player (mpv) runs inside itself.
    Player,
    /// A renderer started on its own: by Studio, a terminal or a script.
    Standalone,
}

/// The authenticated listener, as the engine last said.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Listener {
    /// Not asked yet.
    #[default]
    Unknown,
    /// Running: pairing works.
    On,
    /// Off: the engine's reason, and which way when it said (the config
    /// gives it no address, or it failed to open).
    Off {
        why: String,
        how: Option<ListenerOff>,
    },
}

/// Why the last request came to nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The engine said no, or could not be reached.
    Failed(Failure),
    /// The engine accepted a `begin` and gave no usable code.
    NoCode,
    /// A withdrawn code no longer waited: it was used, replaced by a newer
    /// one, or had expired. Whoever held it may be paired.
    CodeGone,
    /// The engine that answered is not the one asked: another took the
    /// control port in between. Its answer is dropped.
    EngineChanged,
    /// Studio could not start the request (too much under way already).
    NotStarted,
    /// The address chosen for the link is no longer this machine's (it
    /// changed networks): no code was asked, and the choices are this
    /// machine's addresses now.
    AddressGone,
}

/// The engine the answers below are from: where Studio reaches it, and the
/// instance it is there (a restart is another engine, which knows none of
/// the codes the last one gave).
type EngineKey = (SocketAddr, Option<i32>);

/// The engine what a [`Snapshot`] shows is from. An action that changes
/// something carries it: clicked on one engine's list, it is never carried
/// out on another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineId(EngineKey);

impl EngineId {
    /// An engine no connection is to, for a view drawn in a test: an action
    /// that names it is never carried out.
    #[doc(hidden)]
    pub fn unmatched() -> Self {
        Self((SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)), None))
    }
}

/// A code the engine gave, while it lasts.
#[derive(Clone)]
struct Issued {
    name: String,
    role: Role,
    code: String,
    /// The link that carries the code, and its QR code: made once.
    link: String,
    qr: Option<Arc<Qr>>,
    expires: Instant,
    /// No device was paired under the name when the code was asked for: the
    /// list shows the name once the device has used the code, which is
    /// followed. A code for a paired name replaces that device's key once
    /// used, and the list cannot show when.
    new_name: bool,
}

/// While a code for a new name is out and the section is on screen, the
/// list is asked this often, so the device shows as paired once it has.
/// Each request is a connection the engine logs: not more often, and not
/// behind a folded section.
const FOLLOW_EVERY: Duration = Duration::from_secs(5);

/// How long a [`want_follow`] lasts: the section redraws each second while
/// it shows a code.
const FOLLOW_WANTED: Duration = Duration::from_secs(2);

/// The longest a code is shown, whatever the engine says: its codes last ten
/// minutes, and a bigger number is not one of its answers.
const CODE_LIFETIME_MAX: Duration = Duration::from_secs(3600);

/// What the desk knows. Shared with the jobs that ask the engine.
#[derive(Default)]
pub(crate) struct Desk {
    engine: Option<EngineKey>,
    listener: Listener,
    service: Option<bool>,
    clients: Vec<Client>,
    addresses: Vec<Ipv4Addr>,
    issued: Option<Issued>,
    /// The device that used the last code, to say so.
    paired: Option<String>,
    error: Option<Problem>,
    /// What the section asked is under way.
    busy: bool,
    /// The list is being followed, for the [`Desk::generation`] it names.
    following: Option<u64>,
    /// Counts what the section asked and every move to another engine: an
    /// answer to an older request than the last is dropped.
    generation: u64,
    next_follow: Option<Instant>,
    /// Until when the section showing the code is on screen ([`want_follow`]).
    follow_wanted_until: Option<Instant>,
    /// The engine says its instance in every answer (contract revision 16
    /// on): one that does not is another engine.
    checks_instance: bool,
    /// Something changed that whoever draws should see.
    changed: bool,
    /// Where this machine's addresses are read: [`lan_addresses`], or a
    /// test's own. `None` from it: the system could not say.
    address_source: Option<fn() -> Option<Vec<Ipv4Addr>>>,
}

pub(crate) type SharedDesk = Arc<Mutex<Desk>>;

/// The desk, even after a job panicked holding it: what it holds stays
/// consistent field by field, and a section that stops drawing is worse.
fn lock(desk: &SharedDesk) -> std::sync::MutexGuard<'_, Desk> {
    desk.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The engine Studio is connected to, on this machine.
struct Current {
    key: EngineKey,
    /// A player's engine (its capabilities say `embedded`).
    embedded: bool,
    /// Contract revision 16 on: it says its instance in every answer,
    /// refuses a request meant for another, and takes back a code alone
    /// (`withdraw`).
    checks_instance: bool,
}

/// The engine Studio is connected to, when it is on this machine.
fn current_engine(state: &SharedState) -> Option<Current> {
    if state.stats.connection_state() != crate::osc::ConnectionState::Connected {
        return None;
    }
    let target = (*state.stats.target.lock().unwrap())?;
    if !super::remote::target_on_this_machine(state, target) {
        return None;
    }
    let live = state.read();
    let embedded = live
        .app
        .producer_capabilities
        .as_ref()
        .and_then(|caps| caps.get("variant"))
        .and_then(serde_json::Value::as_str)
        == Some("embedded");
    let checks_instance = live
        .app
        .engine_contract_revision()
        .is_some_and(|revision| revision >= crate::osc_contract::PAIR_WITHDRAW_SINCE_REVISION);
    Some(Current {
        key: (target, live.app.producer_epoch),
        embedded,
        checks_instance,
    })
}

/// What the pairing section shows.
#[derive(Default)]
pub struct Snapshot {
    /// Studio is connected to an engine on this machine: pairing applies.
    pub local: bool,
    /// The engine has not been asked yet (or Studio has moved to another).
    pub stale: bool,
    /// What the section asked is under way.
    pub busy: bool,
    pub engine: Option<EngineKind>,
    /// The engine all this is from, for an action to name; `None` while
    /// stale.
    pub shown_for: Option<EngineId>,
    pub listener: Listener,
    pub clients: Vec<Client>,
    /// This machine's LAN addresses, the likely one first.
    pub addresses: Vec<Ipv4Addr>,
    pub code: Option<CodeView>,
    /// The device that just used its code.
    pub paired: Option<String>,
    /// Why the last request came to nothing.
    pub error: Option<Problem>,
}

/// A code to show, and the link that carries it. A credential: the view
/// drops it with the snapshot, and its `Debug` leaves it out.
#[derive(Clone)]
pub struct CodeView {
    pub name: String,
    pub role: Role,
    pub code: String,
    pub link: String,
    /// The link as a QR code, for a phone or a tablet to scan; `None` if
    /// it could not be made (a link too long for one).
    pub qr: Option<Arc<Qr>>,
    pub remaining: Duration,
    /// The engine takes back a code alone ([`Action::Withdraw`]): an older
    /// one keeps it until it is used or expires.
    pub withdrawable: bool,
    /// The name was paired when the code was asked for: once used, the code
    /// replaces that device's key.
    pub replaces: bool,
}

/// A QR code's modules, row by row, dark or light: what a panel draws, with
/// a light margin of [`Qr::QUIET`] modules around it. It encodes a
/// credential: its `Debug` says only its size.
#[derive(Clone, PartialEq, Eq)]
pub struct Qr {
    width: usize,
    dark: Vec<bool>,
}

impl Qr {
    /// The light margin a reader needs around the code, in modules.
    pub const QUIET: usize = 4;

    /// `text` as a QR code, at the medium error correction level: a phone
    /// reads it off a screen at an angle, and a link fits in a small one.
    pub fn of(text: &str) -> Option<Self> {
        let code = qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M)
            .ok()?;
        Some(Self {
            width: code.width(),
            dark: code
                .to_colors()
                .into_iter()
                .map(|colour| colour == qrcode::Color::Dark)
                .collect(),
        })
    }

    /// Modules on a side, without the margin.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Whether the module at column `x`, row `y` is dark.
    pub fn dark(&self, x: usize, y: usize) -> bool {
        x < self.width && y < self.width && self.dark[y * self.width + x]
    }
}

impl std::fmt::Debug for Qr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Qr")
            .field("width", &self.width)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for CodeView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeView")
            .field("name", &self.name)
            .field("role", &self.role)
            .field("remaining", &self.remaining)
            .field("withdrawable", &self.withdrawable)
            .field("replaces", &self.replaces)
            .finish_non_exhaustive()
    }
}

impl Snapshot {
    pub fn read(state: &SharedState, now: Instant) -> Self {
        let Some(current) = current_engine(state) else {
            return Self::default();
        };
        let desk = lock(&state.pairing_desk);
        if desk.engine != Some(current.key) {
            return Self {
                local: true,
                stale: true,
                busy: desk.busy,
                engine: engine_kind(None, current.embedded),
                ..Self::default()
            };
        }
        let code = desk
            .issued
            .as_ref()
            .filter(|issued| issued.expires > now)
            .map(|issued| CodeView {
                name: issued.name.clone(),
                role: issued.role,
                code: issued.code.clone(),
                link: issued.link.clone(),
                qr: issued.qr.clone(),
                remaining: issued.expires - now,
                withdrawable: current.checks_instance,
                replaces: !issued.new_name,
            });
        Self {
            local: true,
            stale: false,
            busy: desk.busy,
            engine: engine_kind(desk.service, current.embedded),
            shown_for: Some(EngineId(current.key)),
            listener: desk.listener.clone(),
            clients: desk.clients.clone(),
            addresses: desk.addresses.clone(),
            code,
            paired: desk.paired.clone(),
            error: desk.error.clone(),
        }
    }
}

/// The engine's own word first (`service`), then what its capabilities say
/// (a player's engine is `embedded`). An engine before the word that is not
/// a player's may be either a service or a standalone run: not said.
fn engine_kind(service: Option<bool>, embedded: bool) -> Option<EngineKind> {
    match service {
        Some(true) => Some(EngineKind::Service),
        _ if embedded => Some(EngineKind::Player),
        Some(false) => Some(EngineKind::Standalone),
        None => None,
    }
}

/// What the section asks for.
#[derive(Clone, PartialEq, Eq)]
pub enum Action {
    /// Ask the engine for its paired devices, and this machine for its
    /// addresses.
    Refresh,
    /// A code for a device `name` as `role`, its link naming `host`, from
    /// the engine `on`.
    Begin {
        on: EngineId,
        name: String,
        role: Role,
        host: Ipv4Addr,
    },
    /// Forget a paired device of the engine `on`, and end its connections.
    Revoke { on: EngineId, name: String },
    /// Take back the code shown, which the engine `on` gave: it forgets
    /// that code, and nothing else.
    Withdraw { on: EngineId },
    /// Stop showing the code. The engine keeps it until it expires.
    Dismiss,
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Action::Refresh => f.write_str("Refresh"),
            Action::Begin {
                on,
                name,
                role,
                host,
            } => f
                .debug_struct("Begin")
                .field("on", on)
                .field("name", name)
                .field("role", role)
                .field("host", host)
                .finish(),
            Action::Revoke { on, name } => f
                .debug_struct("Revoke")
                .field("on", on)
                .field("name", name)
                .finish(),
            Action::Withdraw { on } => f.debug_struct("Withdraw").field("on", on).finish(),
            Action::Dismiss => f.write_str("Dismiss"),
        }
    }
}

/// Act on what the section asked. Nothing is asked of an engine that is not
/// on this machine, nor while something the section asked is under way;
/// `false` then, and the section keeps what it was about to do.
pub fn apply(state: &SharedState, action: Action) -> bool {
    let Some(current) = current_engine(state) else {
        return false;
    };
    let engine = current.key;
    let mut desk = lock(&state.pairing_desk);
    if desk.engine != Some(engine) {
        // Only asking the list moves the desk to another engine. Anything
        // else was clicked on what the section showed of an earlier one.
        if action != Action::Refresh {
            return false;
        }
        desk.reset(Some(engine));
    }
    desk.checks_instance = current.checks_instance;
    // Clicked on another engine's list, however the desk has moved since:
    // a name revoked there must not be revoked here.
    if let Action::Begin { on, .. } | Action::Revoke { on, .. } | Action::Withdraw { on } = &action
        && on.0 != engine
    {
        return false;
    }
    match action {
        Action::Dismiss => {
            desk.issued = None;
            desk.next_follow = None;
            desk.changed = true;
            drop(desk);
            (state.waker)();
            true
        }
        _ if desk.busy => false,
        Action::Refresh => start(state, &mut desk, engine, Job::Refresh),
        Action::Begin {
            name, role, host, ..
        } => {
            let name = name.trim().to_string();
            if name.is_empty() {
                return false;
            }
            start(state, &mut desk, engine, Job::Begin { name, role, host })
        }
        Action::Revoke { name, .. } => start(state, &mut desk, engine, Job::Revoke { name }),
        Action::Withdraw { .. } => {
            let Some((name, code, new_name)) = desk
                .issued
                .as_ref()
                .filter(|_| current.checks_instance)
                .map(|issued| (issued.name.clone(), issued.code.clone(), issued.new_name))
            else {
                return false;
            };
            start(
                state,
                &mut desk,
                engine,
                Job::Withdraw {
                    name,
                    code,
                    new_name,
                },
            )
        }
    }
}

/// What a job asks the engine.
enum Job {
    /// The list, and this machine's addresses.
    Refresh,
    /// The list first, to know whether the name is free, then a code.
    Begin {
        name: String,
        role: Role,
        host: Ipv4Addr,
    },
    Revoke {
        name: String,
    },
    /// That code, and nothing else: the engine checks and drops it at
    /// once, so a device that used it is left paired. A credential, held
    /// by the job until it is sent.
    Withdraw {
        name: String,
        code: String,
        /// The code was for a name no device had: once used, the list
        /// shows it.
        new_name: bool,
    },
    /// The list, to see whether the device has used its code.
    Follow,
}

/// Whose answer a job brings: what the section asked, or the follow-up.
#[derive(Clone, Copy)]
enum Ticket {
    Asked(u64),
    Follow(u64),
}

/// Clears the desk's record of a job when the job ends, answered or not
/// (a job that panics must not leave the section waiting).
struct Done {
    desk: SharedDesk,
    ticket: Ticket,
}

impl Drop for Done {
    fn drop(&mut self) {
        let mut desk = lock(&self.desk);
        match self.ticket {
            Ticket::Asked(generation) if desk.generation == generation && desk.busy => {
                desk.busy = false;
                desk.changed = true;
            }
            Ticket::Follow(generation) if desk.following == Some(generation) => {
                desk.following = None;
            }
            _ => {}
        }
    }
}

fn start(state: &SharedState, desk: &mut Desk, engine: EngineKey, job: Job) -> bool {
    let ticket = if matches!(job, Job::Follow) {
        desk.following = Some(desk.generation);
        Ticket::Follow(desk.generation)
    } else {
        desk.generation += 1;
        desk.busy = true;
        desk.error = None;
        desk.changed = true;
        Ticket::Asked(desk.generation)
    };
    let shared = state.pairing_desk.clone();
    let wake = state.waker.clone();
    let checks_instance = desk.checks_instance;
    let started = state.jobs_start(move || {
        let _done = Done {
            desk: shared.clone(),
            ticket,
        };
        run(&shared, engine, checks_instance, ticket, job);
        drop(_done);
        wake();
    });
    match started {
        Ok(()) => true,
        Err(_) => {
            match ticket {
                Ticket::Asked(_) => {
                    desk.busy = false;
                    desk.error = Some(Problem::NotStarted);
                }
                // The next follow-up tries again.
                Ticket::Follow(_) => desk.following = None,
            }
            false
        }
    }
}

/// The job's work: ask, then settle each answer as it comes. The network
/// and the QR code are done without the desk's lock.
fn run(shared: &SharedDesk, engine: EngineKey, checks_instance: bool, ticket: Ticket, job: Job) {
    let (target, instance) = engine;
    let settle = |request: &Request, answer: Result<Answer, Failure>, known: Known| {
        lock(shared).settle(engine, ticket, request, answer, known, Instant::now())
    };
    match job {
        Job::Refresh => {
            let answer = wire::ask(target, &Request::List);
            // A list the system could not give leaves the choices as they
            // were: it says nothing of them.
            let addresses = addresses_of(shared);
            let mut desk = lock(shared);
            if desk.settle(
                engine,
                ticket,
                &Request::List,
                answer,
                Known::Nothing,
                Instant::now(),
            ) && let Some(addresses) = addresses
            {
                desk.addresses = addresses;
            }
        }
        Job::Follow => {
            settle(
                &Request::List,
                wire::ask(target, &Request::List),
                Known::Nothing,
            );
        }
        Job::Revoke { name } => {
            let request = Request::Revoke { name, instance };
            // Revoking cannot be taken back: asked of the instance whose list
            // the section showed, proven on the connection that carries it.
            // An engine before revision 16 cannot say; Studio's own check
            // (the instance it heard last) is all there is.
            let answer = match instance.filter(|_| checks_instance) {
                Some(instance) => wire::ask_of(target, instance, &request),
                None => wire::ask(target, &request),
            };
            settle(&request, answer, Known::Nothing);
        }
        Job::Withdraw {
            name,
            code,
            new_name,
        } => {
            let request = Request::Withdraw {
                name,
                code,
                instance,
            };
            // The code goes only to the instance whose list the section
            // showed, proven on the connection that carries it.
            let answer = match instance.filter(|_| checks_instance) {
                Some(instance) => wire::ask_of(target, instance, &request),
                None => wire::ask(target, &request),
            };
            settle(&request, answer, Known::Withdrawal { new_name });
        }
        Job::Begin { name, role, host } => {
            // The link names an address of this machine's: one that left
            // with a change of network (the choices were read earlier, and
            // the machine may have none left) would reach nobody. Nothing
            // is asked then, and the choices are read again. A system that
            // cannot list its interfaces proves nothing: the code is asked.
            if let Some(addresses) = addresses_of(shared)
                && !addresses.contains(&host)
            {
                let mut desk = lock(shared);
                if desk.engine == Some(engine)
                    && matches!(ticket, Ticket::Asked(generation) if generation == desk.generation)
                {
                    desk.addresses = addresses;
                    desk.error = Some(Problem::AddressGone);
                    desk.changed = true;
                }
                return;
            }
            let host = host.to_string();
            let request = Request::Begin {
                name: name.clone(),
                role: role.as_str().to_string(),
                instance,
            };
            // The code is asked on the connection whose list was read: of the
            // engine that list came from, proven to be the instance shown
            // when the engine says its instance.
            let mut new_name = false;
            let mut list_settled = false;
            let (list, answer) =
                wire::list_then(target, instance.filter(|_| checks_instance), |list| {
                    // Whether a device is paired under the name now, not when
                    // the list was last asked.
                    new_name = list.as_ref().is_ok_and(|answer| {
                        answer.clients.as_ref().is_some_and(|clients| {
                            !clients.iter().any(|client| client.name == name)
                        })
                    });
                    list_settled = true;
                    settle(&Request::List, list.clone(), Known::Nothing).then(|| request.clone())
                });
            if !list_settled {
                settle(&Request::List, list, Known::Nothing);
            }
            let Some(answer) = answer else {
                return;
            };
            let made = answer.as_ref().ok().and_then(|answer| {
                let link = wire::link(
                    &host,
                    answer.port?,
                    answer.fingerprint.as_deref()?,
                    answer.code.as_deref()?,
                );
                let qr = Qr::of(&link).map(Arc::new);
                Some(Made {
                    name,
                    role,
                    link,
                    qr,
                    // The engine's word, decided as it made the code: a
                    // device may have used an earlier code for the name
                    // since the list was read. The list, from an engine
                    // before the word.
                    new_name: answer.replaces.map_or(new_name, |replaces| !replaces),
                })
            });
            settle(&request, answer, made.map_or(Known::Nothing, Known::Code));
        }
    }
}

/// What a job knew when it asked, to settle its answer with.
enum Known {
    Nothing,
    /// What a `begin` answer is shown with.
    Code(Made),
    /// Whether the code a withdrawal takes back was for a name no device
    /// had: its outcome is said even once the code is no longer shown.
    Withdrawal {
        new_name: bool,
    },
}

/// What a `begin` answer is shown with, made before the desk is locked.
struct Made {
    name: String,
    role: Role,
    link: String,
    qr: Option<Arc<Qr>>,
    new_name: bool,
}

impl Desk {
    /// Forget everything, for `engine`. The generation moves on, so what
    /// was under way for the last engine is dropped when it answers.
    fn reset(&mut self, engine: Option<EngineKey>) {
        *self = Desk {
            engine,
            generation: self.generation + 1,
            changed: true,
            address_source: self.address_source,
            ..Desk::default()
        };
    }

    /// Take an answer to `request` from `engine`. An answer for an engine
    /// the desk has moved away from, to a request older than the last the
    /// section made, or from another engine instance than the one asked, is
    /// dropped. `true` if the answer was taken and was not a refusal.
    fn settle(
        &mut self,
        engine: EngineKey,
        ticket: Ticket,
        request: &Request,
        answer: Result<Answer, Failure>,
        known: Known,
        now: Instant,
    ) -> bool {
        if self.engine != Some(engine) {
            return false;
        }
        let generation = match ticket {
            Ticket::Asked(generation) | Ticket::Follow(generation) => generation,
        };
        if generation != self.generation {
            return false;
        }
        self.changed = true;
        // An engine that says its instance always says it: an answer that
        // does not is from another engine, an older one that took the port.
        let unsaid = self.checks_instance
            && matches!(answer, Ok(_) | Err(Failure::Refused { .. }))
            && wire::instance(&answer).is_none();
        if unsaid || matches!(answer, Err(Failure::OtherEngine(_))) {
            if matches!(ticket, Ticket::Asked(_)) {
                self.error = Some(Problem::EngineChanged);
            }
            return false;
        }
        if let (Some(answered), Some(asked)) = (wire::instance(&answer), engine.1)
            && answered != asked
        {
            // Another engine took the control port since Studio last heard
            // from this one: what it said is not this one's.
            if matches!(ticket, Ticket::Asked(_)) {
                self.error = Some(Problem::EngineChanged);
            }
            return false;
        }
        let answer = match answer {
            Ok(answer) => answer,
            Err(Failure::Refused {
                why,
                listener,
                instance,
            }) if matches!(request, Request::List)
                // An engine before the word says so only of its listener;
                // one that says, says when it is.
                && (listener.is_some() || instance.is_none()) =>
            {
                // Pairing does not work here: say why, and drop the rest,
                // an earlier request's error too.
                self.listener = Listener::Off { why, how: listener };
                self.clients.clear();
                self.issued = None;
                self.error = None;
                self.next_follow = None;
                return false;
            }
            Err(failure) => {
                if matches!(ticket, Ticket::Asked(_)) {
                    self.error = Some(Problem::Failed(failure));
                }
                return false;
            }
        };
        if let Some(clients) = answer.clients {
            self.clients = clients;
            // A device said paired that the engine no longer lists was
            // revoked since, from here or elsewhere.
            if self
                .paired
                .as_ref()
                .is_some_and(|paired| !self.clients.iter().any(|c| &c.name == paired))
            {
                self.paired = None;
            }
        }
        match request {
            Request::List => {
                self.listener = Listener::On;
                if answer.service.is_some() {
                    self.service = answer.service;
                }
                let used = self.issued.as_ref().is_some_and(|issued| {
                    issued.new_name && self.clients.iter().any(|c| c.name == issued.name)
                });
                if used {
                    self.paired = self.issued.take().map(|issued| issued.name);
                    self.next_follow = None;
                }
            }
            Request::Begin { .. } => {
                let expires = answer
                    .expires_seconds
                    .map(|seconds| Duration::from_secs(seconds).min(CODE_LIFETIME_MAX))
                    .and_then(|lifetime| now.checked_add(lifetime));
                let made = match known {
                    Known::Code(made) => Some(made),
                    _ => None,
                };
                match (made, answer.code, expires) {
                    (Some(made), Some(code), Some(expires)) => {
                        self.listener = Listener::On;
                        self.paired = None;
                        self.next_follow = made.new_name.then_some(now + FOLLOW_EVERY);
                        self.issued = Some(Issued {
                            name: made.name,
                            role: made.role,
                            code,
                            link: made.link,
                            qr: made.qr,
                            expires,
                            new_name: made.new_name,
                        });
                    }
                    _ => {
                        self.error = Some(Problem::NoCode);
                        return false;
                    }
                }
            }
            Request::Withdraw { name, code, .. } => {
                // Only the code withdrawn stops showing.
                let was_shown = self
                    .issued
                    .as_ref()
                    .is_some_and(|issued| &issued.name == name && &issued.code == code);
                if was_shown {
                    self.issued = None;
                    self.next_follow = None;
                }
                // What became of it is said even when it is no longer shown
                // (it expired here, or was dismissed, while the engine was
                // asked).
                let new_name = matches!(known, Known::Withdrawal { new_name: true });
                if answer.withdrawn == Some(false) {
                    // Not waiting any more, and the name is listed: the device
                    // used it first, and stays paired.
                    let listed = self.clients.iter().any(|client| &client.name == name);
                    if listed && new_name {
                        self.paired = Some(name.clone());
                    } else {
                        // Used under a paired name (whose device it replaced),
                        // replaced by another code, or expired: not taken
                        // back, and the section says so.
                        self.error = Some(Problem::CodeGone);
                    }
                }
            }
            Request::Revoke { name, .. } => {
                // Revoking a name withdraws its pending code too.
                if self
                    .issued
                    .as_ref()
                    .is_some_and(|issued| &issued.name == name)
                {
                    self.issued = None;
                    self.next_follow = None;
                }
                if self.paired.as_ref() == Some(name) {
                    self.paired = None;
                }
            }
        }
        true
    }
}

/// The service's pass: drop a code once it expires, and everything once
/// Studio is connected to another engine (a moment without one keeps it:
/// the same engine may be back); while a code for a new name is out and on
/// screen, follow the list.
pub fn tick(state: &SharedState, now: Instant) -> Tick {
    // Pairing never asked for: nothing to look at, on every wake.
    {
        let mut desk = lock(&state.pairing_desk);
        if desk.engine.is_none() && desk.issued.is_none() {
            return Tick {
                changed: std::mem::take(&mut desk.changed),
                next: None,
            };
        }
    }
    let current = current_engine(state).map(|current| current.key);
    let connected = state.stats.connection_state() == crate::osc::ConnectionState::Connected;
    let mut desk = lock(&state.pairing_desk);
    let mut changed = std::mem::take(&mut desk.changed);
    if desk.engine.is_some() && desk.engine != current && connected {
        desk.reset(None);
        desk.changed = false;
        changed = true;
    }
    if desk
        .issued
        .as_ref()
        .is_some_and(|issued| issued.expires <= now)
    {
        desk.issued = None;
        desk.next_follow = None;
        changed = true;
    }
    if let (Some(engine), Some(follow)) = (desk.engine, desk.next_follow)
        && follow <= now
        && desk.issued.is_some()
        && current == Some(engine)
    {
        desk.next_follow = Some(now + FOLLOW_EVERY);
        let wanted = desk.follow_wanted_until.is_some_and(|until| until > now);
        if wanted && !desk.busy && desk.following.is_none() {
            start(state, &mut desk, engine, Job::Follow);
        }
    }
    // A follow-up waits for this engine: without it, its time passing
    // wakes nobody, and it is taken when the engine is back.
    let next = [
        desk.issued.as_ref().map(|issued| issued.expires),
        desk.next_follow
            .filter(|_| desk.engine.is_some() && desk.engine == current),
    ]
    .into_iter()
    .flatten()
    .min();
    Tick { changed, next }
}

/// The section showing the code is on screen: follow the list for a moment.
/// The UI says so each time it draws the code; folded or closed, it stops.
pub fn want_follow(state: &SharedState, now: Instant) {
    lock(&state.pairing_desk).follow_wanted_until = Some(now + FOLLOW_WANTED);
}

/// This machine's addresses, from the desk's source.
fn addresses_of(shared: &SharedDesk) -> Option<Vec<Ipv4Addr>> {
    let source = lock(shared).address_source;
    source.unwrap_or(lan_addresses)()
}

/// This machine's IPv4 addresses another machine could reach: not loopback,
/// not link-local. The one the default route leaves from first, which is the
/// LAN address in most homes; the private ranges next. `None` when the system
/// cannot list its interfaces; none of them reachable is an empty list.
fn lan_addresses() -> Option<Vec<Ipv4Addr>> {
    let mut addresses: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .filter_map(|interface| match interface.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() => {
                Some(ip)
            }
            _ => None,
        })
        .collect();
    addresses.sort();
    addresses.dedup();
    rank(&mut addresses, routed_address());
    Some(addresses)
}

/// The address this machine would send from to the rest of the network: a
/// datagram socket connected (nothing is sent) to a documentation address,
/// which the default route covers.
fn routed_address() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

/// The routed address first, then the private ranges, the rest after.
fn rank(addresses: &mut [Ipv4Addr], routed: Option<Ipv4Addr>) {
    addresses.sort_by_key(|ip| (Some(*ip) != routed, !ip.is_private()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::commands::tests::state;
    use crate::osc_contract;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::Ordering;

    /// A state connected to an engine at `target`, instance `epoch`, of
    /// this contract revision.
    fn connected(target: SocketAddr, epoch: i32) -> SharedState {
        let state = state();
        *state.stats.target.lock().unwrap() = Some(target);
        state.stats.registered.store(true, Ordering::Relaxed);
        let mut live = state.inner.lock().unwrap();
        live.app.producer_epoch = Some(epoch);
        live.app.producer_capabilities = Some(serde_json::json!({
            "contractRevision": osc_contract::CONTRACT_REVISION
        }));
        drop(live);
        // This machine has the address the tests' links name.
        lock(&state.pairing_desk).address_source =
            Some(|| Some(vec![Ipv4Addr::new(192, 168, 1, 20)]));
        state
    }

    /// The engine Studio is connected to, as a section that has read its
    /// list names it (the desk is moved there without asking anything).
    fn shown(state: &SharedState) -> EngineId {
        let key = current_engine(state).expect("an engine").key;
        let mut desk = lock(&state.pairing_desk);
        if desk.engine != Some(key) {
            desk.reset(Some(key));
        }
        EngineId(key)
    }

    /// An engine on loopback answering each request with the next reply, as
    /// many as there are, several on one connection if asked, and handing
    /// back what it was asked: each address, after `& ` when it came on the
    /// connection of the request before, with `@` and the instance it was
    /// meant for when it named one. A further request on the connection of
    /// the last reply is written down too, unanswered.
    fn fake_engine(replies: Vec<String>) -> (SocketAddr, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        // A request that never comes ends the engine, not the test run: the
        // test then fails on what was asked.
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let handle = std::thread::spawn(move || {
            // One entry per request: as many as there are replies, and one
            // more if asked on the connection of the last.
            let mut asked = Vec::new();
            let mut replies = replies.into_iter().peekable();
            while replies.peek().is_some() {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() > deadline {
                                return asked;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("{e}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                // Every request on the connection, until the client is done;
                // one after the first is marked `& `.
                let mut first = true;
                while let Ok(Some(packet)) = osc_contract::stream::read_frame(&mut stream, 1 << 16)
                {
                    if let rosc::OscPacket::Message(message) =
                        rosc::decoder::decode_udp(&packet).unwrap().1
                    {
                        let meant_for = message.args.iter().find_map(|arg| match arg {
                            rosc::OscType::Int(instance) => Some(*instance),
                            _ => None,
                        });
                        let addr = match meant_for {
                            Some(instance) => format!("{}@{instance}", message.addr),
                            None => message.addr,
                        };
                        asked.push(if first { addr } else { format!("& {addr}") });
                        first = false;
                    }
                    // Written down even when there is no reply left for it.
                    let Some(reply) = replies.next() else {
                        return asked;
                    };
                    let packet =
                        rosc::encoder::encode(&rosc::OscPacket::Message(rosc::OscMessage {
                            addr: osc_contract::PAIR_REPLY.into(),
                            args: vec![rosc::OscType::String(reply)],
                        }))
                        .unwrap();
                    if stream
                        .write_all(&osc_contract::stream::frame(&packet).unwrap())
                        .is_err()
                    {
                        break;
                    }
                }
            }
            asked
        });
        (addr, handle)
    }

    /// Wait for what is under way to be answered.
    fn settled(state: &SharedState) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while {
            let desk = lock(&state.pairing_desk);
            desk.busy || desk.following.is_some()
        } {
            assert!(Instant::now() < deadline, "no answer");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    const CODE: &str = "QWER-TYUI-OPAS";

    /// The list with these names, from engine instance `instance`.
    fn list_reply(names: &[&str], instance: i32) -> String {
        let clients: Vec<String> = names
            .iter()
            .map(|name| format!(r#"{{"name":"{name}","role":"operator"}}"#))
            .collect();
        format!(
            r#"{{"ok":true,"clients":[{}],"instance":{instance}}}"#,
            clients.join(",")
        )
    }

    fn begin_reply(instance: i32) -> String {
        format!(
            r#"{{"ok":true,"code":"{CODE}","expiresSeconds":600,"fingerprint":"sha384:ab","port":9443,"instance":{instance}}}"#
        )
    }

    /// The state's engine is from before contract revision 16.
    fn older(state: &SharedState) {
        state.inner.lock().unwrap().app.producer_capabilities = Some(serde_json::json!({
            "contractRevision": osc_contract::PAIR_WITHDRAW_SINCE_REVISION - 1
        }));
    }

    /// A code for `name`, asked of the engine the section shows.
    fn begin(state: &SharedState, name: &str) -> Action {
        Action::Begin {
            on: shown(state),
            name: name.into(),
            role: Role::Operator,
            host: Ipv4Addr::new(192, 168, 1, 20),
        }
    }

    /// `address` meant for engine instance `instance`, as the fake engine
    /// writes it down.
    fn meant(address: &str, instance: i32) -> String {
        format!("{address}@{instance}")
    }

    #[test]
    fn a_code_is_shown_with_its_link_and_dropped_once_it_expires() {
        let (addr, engine) = fake_engine(vec![list_reply(&[], 7), begin_reply(7)]);
        let state = connected(addr, 7);
        let now = Instant::now();
        assert!(apply(&state, begin(&state, "tablet")));
        settled(&state);
        // The list first: whether the name is free is asked, not assumed.
        // The code is asked of the engine read, and of no other.
        assert_eq!(
            engine.join().unwrap(),
            [
                osc_contract::PAIR_LIST.to_string(),
                format!("& {}", meant(osc_contract::PAIR_BEGIN, 7))
            ]
        );

        let shown = Snapshot::read(&state, Instant::now());
        let code = shown.code.expect("the code");
        assert_eq!(code.code, CODE);
        assert_eq!(code.role, Role::Operator);
        assert_eq!(
            code.link,
            format!("omniphony://192.168.1.20:9443/?fp=sha384:ab&code={CODE}")
        );
        // What a phone scans is the link, and nothing else.
        let qr = code.qr.as_ref().expect("the QR code");
        assert_eq!(read_qr(qr), code.link);
        assert!(!format!("{qr:?}").contains("true"));
        assert!(code.remaining <= Duration::from_secs(600));
        assert!(code.remaining > Duration::from_secs(590));
        assert!(code.withdrawable);
        assert_eq!(shown.listener, Listener::On);

        // The service drops it when it expires, and says when that is.
        let expires = state
            .pairing_desk
            .lock()
            .unwrap()
            .issued
            .as_ref()
            .unwrap()
            .expires;
        assert_eq!(
            tick(&state, now).next.map(|next| next <= expires),
            Some(true)
        );
        let late = expires + Duration::from_millis(1);
        assert!(tick(&state, late).changed);
        assert!(Snapshot::read(&state, late).code.is_none());
        assert!(lock(&state.pairing_desk).issued.is_none());
    }

    /// An engine whose listener is off: the section shows its reason, and
    /// nothing else from that engine.
    #[test]
    fn an_engine_that_refuses_says_why() {
        let reason =
            "the authenticated listener is off: set render.remote_control_port in config.yaml";
        let (addr, engine) = fake_engine(vec![format!(
            r#"{{"ok":false,"error":"{reason}","listener":"unconfigured","instance":1}}"#
        )]);
        let state = connected(addr, 1);
        assert!(apply(&state, Action::Refresh));
        settled(&state);
        engine.join().unwrap();
        let shown = Snapshot::read(&state, Instant::now());
        assert_eq!(
            shown.listener,
            Listener::Off {
                why: reason.into(),
                how: Some(ListenerOff::Unconfigured)
            }
        );
        assert!(shown.clients.is_empty());
        assert!(
            shown.error.is_none(),
            "a listener that is off is not an error"
        );
        assert!(!shown.stale);

        // An engine before the word: a refused list is its listener.
        let (addr, engine) = fake_engine(vec![format!(r#"{{"ok":false,"error":"{reason}"}}"#)]);
        let state = connected(addr, 1);
        older(&state);
        assert!(apply(&state, Action::Refresh));
        settled(&state);
        engine.join().unwrap();
        assert_eq!(
            Snapshot::read(&state, Instant::now()).listener,
            Listener::Off {
                why: reason.into(),
                how: None
            }
        );

        // An engine that says, and refuses the list for something else: an
        // error, not its listener.
        let (addr, engine) = fake_engine(vec![
            r#"{"ok":false,"error":"pairing is asked from the engine's own machine","instance":1}"#
                .into(),
        ]);
        let state = connected(addr, 1);
        assert!(apply(&state, Action::Refresh));
        settled(&state);
        engine.join().unwrap();
        let shown = Snapshot::read(&state, Instant::now());
        assert_eq!(shown.listener, Listener::Unknown);
        assert!(matches!(
            shown.error,
            Some(Problem::Failed(Failure::Refused { listener: None, .. }))
        ));

        // A refused code is the engine's words too, and not its listener.
        let (addr, engine) = fake_engine(vec![
            list_reply(&[], 1),
            r#"{"ok":false,"error":"a client name is 1 to 64 characters","instance":1}"#.into(),
        ]);
        let state = connected(addr, 1);
        assert!(apply(&state, begin(&state, "x")));
        settled(&state);
        engine.join().unwrap();
        let shown = Snapshot::read(&state, Instant::now());
        assert_eq!(
            shown.error,
            Some(Problem::Failed(Failure::Refused {
                why: "a client name is 1 to 64 characters".into(),
                listener: None,
                instance: Some(1),
            }))
        );
        assert!(shown.code.is_none());
        assert_eq!(shown.listener, Listener::On);
    }

    #[test]
    fn the_list_names_the_engine_and_a_revocation_withdraws_the_code() {
        let list = r#"{"ok":true,"clients":[{"name":"phone","role":"viewer"}],"port":9443,"fingerprint":"sha384:ab","service":true,"instance":3}"#;
        let (addr, engine) = fake_engine(vec![
            list.into(),
            list.into(),
            begin_reply(3),
            list.into(),
            r#"{"ok":true,"clients":[{"name":"phone","role":"viewer"}],"instance":3}"#.into(),
        ]);
        let state = connected(addr, 3);
        assert!(apply(&state, Action::Refresh));
        settled(&state);
        let shown = Snapshot::read(&state, Instant::now());
        assert_eq!(shown.engine, Some(EngineKind::Service));
        assert_eq!(shown.clients.len(), 1);

        assert!(apply(&state, begin(&state, "tablet")));
        settled(&state);
        let shown = Snapshot::read(&state, Instant::now());
        assert!(shown.code.is_some());
        assert!(apply(
            &state,
            Action::Revoke {
                on: shown.shown_for.unwrap(),
                name: "tablet".into()
            }
        ));
        settled(&state);
        assert!(Snapshot::read(&state, Instant::now()).code.is_none());
        assert_eq!(
            engine.join().unwrap(),
            [
                osc_contract::PAIR_LIST.to_string(),
                osc_contract::PAIR_LIST.to_string(),
                format!("& {}", meant(osc_contract::PAIR_BEGIN, 3)),
                // The instance proven on the connection that revokes.
                osc_contract::PAIR_LIST.to_string(),
                format!("& {}", meant(osc_contract::PAIR_REVOKE, 3))
            ]
        );
    }

    /// While a code is out the list is followed; once it shows the new
    /// device, the code is gone and the section says it paired.
    #[test]
    fn a_device_that_used_its_code_shows_as_paired() {
        let (addr, engine) = fake_engine(vec![
            list_reply(&[], 3),
            begin_reply(3),
            list_reply(&["tablet"], 3),
        ]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        // Not due yet: nothing asked.
        tick(&state, Instant::now());
        assert!(lock(&state.pairing_desk).following.is_none());
        assert!(Snapshot::read(&state, Instant::now()).code.is_some());
        let tick_at = Instant::now() + FOLLOW_EVERY + Duration::from_millis(1);
        // Not on screen: nothing asked.
        tick(&state, tick_at);
        assert!(lock(&state.pairing_desk).following.is_none());
        let tick_at = tick_at + FOLLOW_EVERY;
        want_follow(&state, tick_at);
        tick(&state, tick_at);
        settled(&state);
        engine.join().unwrap();
        let shown = Snapshot::read(&state, Instant::now());
        assert!(shown.code.is_none());
        assert_eq!(shown.paired.as_deref(), Some("tablet"));
        assert!(
            !shown.busy,
            "the follow-up is not something the section asked"
        );
    }

    /// Another engine (or the same one restarted) never shows what this
    /// one said, and the code goes with it.
    #[test]
    fn leaving_the_engine_drops_the_code() {
        let (addr, engine) = fake_engine(vec![list_reply(&[], 3), begin_reply(3)]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        engine.join().unwrap();
        state.inner.lock().unwrap().app.producer_epoch = Some(4);
        let shown = Snapshot::read(&state, Instant::now());
        assert!(shown.code.is_none() && shown.stale);
        assert!(tick(&state, Instant::now()).changed);
        assert!(lock(&state.pairing_desk).issued.is_none());
    }

    /// A moment without an engine is not leaving it: the same engine back,
    /// the code is still its code.
    #[test]
    fn a_moment_without_the_engine_keeps_the_code() {
        let (addr, engine) = fake_engine(vec![list_reply(&[], 3), begin_reply(3)]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        engine.join().unwrap();
        let expires = lock(&state.pairing_desk).issued.as_ref().unwrap().expires;
        state.stats.registered.store(false, Ordering::Relaxed);
        // Long past the follow-up: without the engine it waits, and the
        // service is not woken for it again and again.
        let late = Instant::now() + FOLLOW_EVERY * 3;
        assert_eq!(tick(&state, late).next, Some(expires));
        assert!(!Snapshot::read(&state, Instant::now()).local);
        state.stats.registered.store(true, Ordering::Relaxed);
        tick(&state, Instant::now());
        assert!(Snapshot::read(&state, Instant::now()).code.is_some());
    }

    /// The engine's answer to a withdrawal: whether the code still waited,
    /// and the list.
    fn withdraw_reply(withdrawn: bool, names: &[&str], instance: i32) -> String {
        list_reply(names, instance).replacen(
            r#"{"ok":true,"#,
            &format!(r#"{{"ok":true,"withdrawn":{withdrawn},"#),
            1,
        )
    }

    /// A code is taken back by naming it: for a free name, and for a name
    /// already paired, whose device stays paired. Nothing is revoked.
    #[test]
    fn a_code_is_withdrawn_by_naming_it() {
        let (addr, engine) = fake_engine(vec![
            list_reply(&["phone"], 3),
            begin_reply(3),
            list_reply(&["phone"], 3),
            withdraw_reply(true, &["phone"], 3),
            list_reply(&["phone"], 3),
            begin_reply(3),
            list_reply(&["phone"], 3),
            withdraw_reply(true, &["phone"], 3),
        ]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        let on = shown(&state);
        assert!(apply(&state, Action::Withdraw { on }));
        settled(&state);
        let after = Snapshot::read(&state, Instant::now());
        assert!(after.code.is_none());
        assert_eq!(after.paired, None);

        apply(&state, begin(&state, "phone"));
        settled(&state);
        let code = Snapshot::read(&state, Instant::now()).code.unwrap();
        assert!(code.withdrawable && code.replaces);
        // Nothing to follow for it: the name is listed already.
        assert!(lock(&state.pairing_desk).next_follow.is_none());
        assert!(apply(&state, Action::Withdraw { on }));
        settled(&state);
        let after = Snapshot::read(&state, Instant::now());
        assert!(after.code.is_none());
        assert_eq!(after.clients.len(), 1, "the paired phone stays");
        assert_eq!(
            engine.join().unwrap(),
            [
                osc_contract::PAIR_LIST.to_string(),
                format!("& {}", meant(osc_contract::PAIR_BEGIN, 3)),
                osc_contract::PAIR_LIST.to_string(),
                format!("& {}", meant(osc_contract::PAIR_WITHDRAW, 3)),
                osc_contract::PAIR_LIST.to_string(),
                format!("& {}", meant(osc_contract::PAIR_BEGIN, 3)),
                osc_contract::PAIR_LIST.to_string(),
                format!("& {}", meant(osc_contract::PAIR_WITHDRAW, 3)),
            ]
        );
    }

    /// The device used the code first: the engine says it no longer
    /// waited, and the section shows the device as paired.
    #[test]
    fn withdrawing_a_used_code_unpairs_nobody() {
        let (addr, engine) = fake_engine(vec![
            list_reply(&[], 3),
            begin_reply(3),
            list_reply(&["tablet"], 3),
            withdraw_reply(false, &["tablet"], 3),
        ]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        assert!(apply(&state, Action::Withdraw { on: shown(&state) }));
        settled(&state);
        let shown = Snapshot::read(&state, Instant::now());
        assert!(shown.code.is_none());
        assert_eq!(shown.paired.as_deref(), Some("tablet"));
        assert_eq!(shown.error, None);
        assert_eq!(
            engine.join().unwrap(),
            [
                osc_contract::PAIR_LIST.to_string(),
                format!("& {}", meant(osc_contract::PAIR_BEGIN, 3)),
                osc_contract::PAIR_LIST.to_string(),
                format!("& {}", meant(osc_contract::PAIR_WITHDRAW, 3)),
            ],
            "no revocation"
        );
    }

    /// An engine before `withdraw` cannot take back a code alone: the
    /// section offers nothing, and nothing is asked.
    #[test]
    fn an_older_engine_is_not_asked_to_withdraw() {
        let (addr, engine) = fake_engine(vec![list_reply(&[], 3), begin_reply(3)]);
        let state = connected(addr, 3);
        older(&state);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        let code = Snapshot::read(&state, Instant::now()).code.unwrap();
        assert!(!code.withdrawable);
        assert!(!apply(&state, Action::Withdraw { on: shown(&state) }));
        assert_eq!(engine.join().unwrap().len(), 2, "nothing more asked");
    }

    /// A code that no longer waited when it was withdrawn (here, used under
    /// a name already paired, whose device it replaced) is not said to be
    /// taken back: the section says it was gone.
    #[test]
    fn a_code_gone_before_its_withdrawal_is_said_to_be() {
        let (addr, engine) = fake_engine(vec![
            list_reply(&["phone"], 3),
            begin_reply(3),
            list_reply(&["phone"], 3),
            withdraw_reply(false, &["phone"], 3),
        ]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "phone"));
        settled(&state);
        assert!(apply(&state, Action::Withdraw { on: shown(&state) }));
        settled(&state);
        engine.join().unwrap();
        let after = Snapshot::read(&state, Instant::now());
        assert!(after.code.is_none());
        assert_eq!(after.paired, None);
        assert_eq!(after.error, Some(Problem::CodeGone));
    }

    /// The address chosen for the link left with a change of network: no
    /// code is asked with it, the section says why, and the choices are
    /// this machine's addresses now.
    #[test]
    fn a_code_is_not_asked_with_an_address_that_left() {
        // The engine is gone before the test asks anything: a request would
        // fail to connect, and the error would not be AddressGone.
        let (addr, engine) = fake_engine(Vec::new());
        engine.join().unwrap();
        let state = connected(addr, 3);
        lock(&state.pairing_desk).address_source = Some(|| Some(vec![Ipv4Addr::new(10, 0, 0, 7)]));
        assert!(apply(&state, begin(&state, "tablet")));
        settled(&state);
        let shown = Snapshot::read(&state, Instant::now());
        assert!(shown.code.is_none());
        assert_eq!(shown.error, Some(Problem::AddressGone));
        assert_eq!(shown.addresses, [Ipv4Addr::new(10, 0, 0, 7)]);

        // Off its only network, the machine has no address left: refused
        // as well, and no choice is left to offer.
        let (addr, engine) = fake_engine(Vec::new());
        engine.join().unwrap();
        let state = connected(addr, 3);
        self::shown(&state);
        {
            let mut desk = lock(&state.pairing_desk);
            desk.address_source = Some(|| Some(Vec::new()));
            desk.addresses = vec![Ipv4Addr::new(192, 168, 1, 20)];
        }
        assert!(apply(&state, begin(&state, "tablet")));
        settled(&state);
        let shown = Snapshot::read(&state, Instant::now());
        assert_eq!(shown.error, Some(Problem::AddressGone));
        assert!(shown.addresses.is_empty());
    }

    /// A system that cannot list its interfaces says nothing about the
    /// address chosen: the code is asked.
    #[test]
    fn an_unreadable_address_list_does_not_refuse_the_code() {
        // Nor does a refresh clear the choices with it.
        let (addr, engine) = fake_engine(vec![list_reply(&[], 3), list_reply(&[], 3)]);
        let state = connected(addr, 3);
        apply(&state, Action::Refresh);
        settled(&state);
        lock(&state.pairing_desk).address_source = Some(|| None);
        apply(&state, Action::Refresh);
        settled(&state);
        engine.join().unwrap();
        assert_eq!(
            Snapshot::read(&state, Instant::now()).addresses,
            [Ipv4Addr::new(192, 168, 1, 20)]
        );

        let (addr, engine) = fake_engine(vec![list_reply(&[], 3), begin_reply(3)]);
        let state = connected(addr, 3);
        lock(&state.pairing_desk).address_source = Some(|| None);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        engine.join().unwrap();
        assert!(Snapshot::read(&state, Instant::now()).code.is_some());
    }

    /// The listener found off by a follow-up drops what an earlier request
    /// failed with: the section shows the engine's reason, not an old error
    /// as the check's.
    #[test]
    fn the_listener_off_drops_an_earlier_error() {
        let (addr, engine) = fake_engine(vec![
            r#"{"ok":false,"error":"no address","listener":"unconfigured","instance":3}"#.into(),
        ]);
        let state = connected(addr, 3);
        shown(&state);
        let ticket = {
            let mut desk = lock(&state.pairing_desk);
            desk.error = Some(Problem::Failed(Failure::NoAnswer));
            Ticket::Follow(desk.generation)
        };
        let engine_key = lock(&state.pairing_desk).engine.unwrap();
        run(&state.pairing_desk, engine_key, true, ticket, Job::Follow);
        engine.join().unwrap();
        let shown = Snapshot::read(&state, Instant::now());
        assert!(matches!(shown.listener, Listener::Off { .. }));
        assert_eq!(shown.error, None);
    }

    /// The code was withdrawn while it expired here: what became of it is
    /// said all the same, though it is no longer shown.
    #[test]
    fn a_withdrawal_answered_once_the_code_expired_still_says_what_became_of_it() {
        for (new_name, listed, paired, error) in [
            (false, true, None, Some(Problem::CodeGone)),
            (true, false, None, Some(Problem::CodeGone)),
            (true, true, Some("phone"), None),
        ] {
            let (addr, engine) = fake_engine(vec![list_reply(&[], 3), begin_reply(3)]);
            let state = connected(addr, 3);
            apply(&state, begin(&state, "phone"));
            settled(&state);
            engine.join().unwrap();
            let engine_key = lock(&state.pairing_desk).engine.unwrap();
            // The code expires while the withdrawal is asked.
            tick(&state, Instant::now() + CODE_LIFETIME_MAX);
            let mut desk = lock(&state.pairing_desk);
            assert!(desk.issued.is_none());
            desk.generation += 1;
            let ticket = Ticket::Asked(desk.generation);
            let clients = listed.then(|| Client {
                name: "phone".into(),
                role: "operator".into(),
            });
            assert!(desk.settle(
                engine_key,
                ticket,
                &Request::Withdraw {
                    name: "phone".into(),
                    code: CODE.into(),
                    instance: Some(3),
                },
                Ok(Answer {
                    withdrawn: Some(false),
                    clients: Some(clients.into_iter().collect()),
                    instance: Some(3),
                    ..Answer::default()
                }),
                Known::Withdrawal { new_name },
                Instant::now(),
            ));
            assert_eq!(desk.paired.as_deref(), paired, "{new_name} {listed}");
            assert_eq!(desk.error, error, "{new_name} {listed}");
        }
    }

    /// The engine says, as it makes the code, whether a device is paired
    /// under the name: one that used an earlier code since the list was
    /// read is replaced by this one, which is not dropped when the list
    /// shows its name; and a name revoked since is followed.
    #[test]
    fn a_code_replaces_what_the_engine_says_it_replaces() {
        let replacing =
            begin_reply(3).replacen(r#"{"ok":true,"#, r#"{"ok":true,"replaces":true,"#, 1);
        let (addr, engine) = fake_engine(vec![
            list_reply(&[], 3),
            replacing,
            list_reply(&["tablet"], 3),
        ]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        let code = Snapshot::read(&state, Instant::now()).code.unwrap();
        assert!(code.replaces, "the engine's word, not the list's");
        assert!(lock(&state.pairing_desk).next_follow.is_none());
        assert!(apply(&state, Action::Refresh));
        settled(&state);
        engine.join().unwrap();
        let after = Snapshot::read(&state, Instant::now());
        assert!(after.code.is_some(), "still usable, still withdrawable");
        assert_eq!(after.paired, None);

        let new = begin_reply(3).replacen(r#"{"ok":true,"#, r#"{"ok":true,"replaces":false,"#, 1);
        let (addr, engine) = fake_engine(vec![list_reply(&["tablet"], 3), new]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        engine.join().unwrap();
        let code = Snapshot::read(&state, Instant::now()).code.unwrap();
        assert!(!code.replaces, "revoked since the list was read");
        assert!(lock(&state.pairing_desk).next_follow.is_some());
    }

    /// A device shown as paired that a later list no longer names (revoked
    /// from a terminal, say) is no longer said to be paired.
    #[test]
    fn a_device_no_longer_listed_is_no_longer_said_paired() {
        let (addr, engine) = fake_engine(vec![
            list_reply(&[], 3),
            begin_reply(3),
            list_reply(&["tablet"], 3),
            list_reply(&[], 3),
        ]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        assert!(apply(&state, Action::Refresh));
        settled(&state);
        let shown = Snapshot::read(&state, Instant::now());
        assert_eq!(shown.paired.as_deref(), Some("tablet"));
        assert!(apply(&state, Action::Refresh));
        settled(&state);
        engine.join().unwrap();
        let shown = Snapshot::read(&state, Instant::now());
        assert_eq!(shown.paired, None);
        assert!(shown.clients.is_empty());
    }

    /// An engine of revision 16 says its instance in every answer: one that
    /// does not, an older engine that took the port, is another engine, and
    /// what it says is dropped.
    #[test]
    fn an_answer_that_does_not_say_its_instance_is_another_engines() {
        let (addr, engine) = fake_engine(vec![r#"{"ok":true,"clients":[]}"#.into()]);
        let state = connected(addr, 3);
        assert!(apply(&state, Action::Refresh));
        settled(&state);
        engine.join().unwrap();
        let shown = Snapshot::read(&state, Instant::now());
        assert_eq!(shown.error, Some(Problem::EngineChanged));
        assert_eq!(shown.listener, Listener::Unknown);

        // An engine before revision 16 never says it: its answer is its own.
        let (addr, engine) = fake_engine(vec![r#"{"ok":true,"clients":[]}"#.into()]);
        let state = connected(addr, 3);
        older(&state);
        assert!(apply(&state, Action::Refresh));
        settled(&state);
        engine.join().unwrap();
        assert_eq!(
            Snapshot::read(&state, Instant::now()).listener,
            Listener::On
        );
    }

    /// A change goes only to the instance whose list the section showed,
    /// proven on the connection that carries it: another instance there, or
    /// one that cannot say (an older engine, which would not refuse it), is
    /// asked nothing more.
    #[test]
    fn a_revocation_reaches_only_the_engine_shown() {
        for list in [
            list_reply(&["tablet"], 4),
            r#"{"ok":true,"clients":[]}"#.into(),
        ] {
            let (addr, engine) = fake_engine(vec![list_reply(&["tablet"], 3), list]);
            let state = connected(addr, 3);
            assert!(apply(&state, Action::Refresh));
            settled(&state);
            let on = Snapshot::read(&state, Instant::now()).shown_for.unwrap();
            assert!(apply(
                &state,
                Action::Revoke {
                    on,
                    name: "tablet".into()
                }
            ));
            settled(&state);
            assert_eq!(
                engine.join().unwrap(),
                [osc_contract::PAIR_LIST, osc_contract::PAIR_LIST],
                "no revocation"
            );
            let shown = Snapshot::read(&state, Instant::now());
            assert_eq!(shown.error, Some(Problem::EngineChanged));
            assert_eq!(shown.clients.len(), 1, "the list read before stays");
        }

        // No code is asked of an engine that took the port between the
        // click and the list, or of one that cannot say its instance (the
        // desk refuses that list). That the code is asked on the list's own
        // connection is what the `& ` in the tests above shows.
        for list in [list_reply(&[], 4), r#"{"ok":true,"clients":[]}"#.into()] {
            let (addr, engine) = fake_engine(vec![list]);
            let state = connected(addr, 3);
            assert!(apply(&state, begin(&state, "tablet")));
            settled(&state);
            assert_eq!(
                engine.join().unwrap(),
                [osc_contract::PAIR_LIST],
                "no code asked"
            );
            let shown = Snapshot::read(&state, Instant::now());
            assert_eq!(shown.error, Some(Problem::EngineChanged));
            assert!(shown.code.is_none());
        }

        // The engine refuses a request meant for another instance: said so.
        let (addr, engine) = fake_engine(vec![
            list_reply(&[], 3),
            r#"{"ok":false,"error":"another engine answers on this port now","instance":4}"#.into(),
        ]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        engine.join().unwrap();
        let shown = Snapshot::read(&state, Instant::now());
        assert_eq!(shown.error, Some(Problem::EngineChanged));
        assert!(shown.code.is_none());
    }

    /// What the section showed of an engine Studio has left is never acted
    /// on: not before the desk notices, not once the service has dropped
    /// it, and not once the section has read the new engine's list.
    #[test]
    fn a_click_for_the_engine_just_left_does_nothing() {
        let (addr, engine) = fake_engine(vec![list_reply(&[], 3), begin_reply(3)]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        engine.join().unwrap();
        let old = Snapshot::read(&state, Instant::now()).shown_for.unwrap();
        let clicks = || {
            [
                Action::Withdraw { on: old },
                Action::Revoke {
                    on: old,
                    name: "tablet".into(),
                },
                Action::Begin {
                    on: old,
                    name: "phone".into(),
                    role: Role::Viewer,
                    host: Ipv4Addr::new(192, 168, 1, 20),
                },
            ]
        };
        state.inner.lock().unwrap().app.producer_epoch = Some(4);
        for click in clicks() {
            assert!(!apply(&state, click.clone()), "{click:?}");
        }
        assert!(!apply(&state, Action::Dismiss));
        assert!(Snapshot::read(&state, Instant::now()).stale);
        // The service has dropped the last engine's answers.
        tick(&state, Instant::now());
        assert_eq!(lock(&state.pairing_desk).engine, None);
        for click in clicks() {
            assert!(!apply(&state, click.clone()), "{click:?}");
        }
        // The desk is at the new engine.
        shown(&state);
        for click in clicks() {
            assert!(!apply(&state, click.clone()), "{click:?}");
        }
        assert!(!lock(&state.pairing_desk).busy, "nothing was asked");
    }

    /// The engine that answers is not the one asked (another took the port
    /// in between): what it says is dropped, and the section says why.
    #[test]
    fn an_answer_from_another_engine_is_dropped() {
        let (addr, engine) = fake_engine(vec![list_reply(&[], 8)]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        engine.join().unwrap();
        let shown = Snapshot::read(&state, Instant::now());
        assert!(shown.code.is_none());
        assert_eq!(shown.error, Some(Problem::EngineChanged));
        assert_eq!(shown.listener, Listener::Unknown);
    }

    /// An engine's number is not trusted to fit an `Instant`, and an
    /// answer to a request the section has moved past is dropped.
    #[test]
    fn a_wild_lifetime_or_a_late_answer_changes_nothing_it_should_not() {
        let (addr, engine) = fake_engine(vec![
            list_reply(&[], 3),
            format!(
                r#"{{"ok":true,"code":"{CODE}","expiresSeconds":{},"fingerprint":"sha384:ab","port":9443,"instance":3}}"#,
                u64::MAX
            ),
        ]);
        let state = connected(addr, 3);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        engine.join().unwrap();
        let code = Snapshot::read(&state, Instant::now()).code.unwrap();
        assert!(code.remaining <= CODE_LIFETIME_MAX);

        let engine_key = lock(&state.pairing_desk).engine.unwrap();
        let mut desk = lock(&state.pairing_desk);
        let old = Ticket::Asked(desk.generation - 1);
        assert!(!desk.settle(
            engine_key,
            old,
            &Request::Revoke {
                name: "tablet".into(),
                instance: Some(3),
            },
            Ok(Answer::default()),
            Known::Nothing,
            Instant::now(),
        ));
        assert!(desk.issued.is_some(), "a late revocation withdraws nothing");
    }

    /// A job that ends without settling (it panicked) does not leave the
    /// section waiting.
    #[test]
    fn a_job_that_dies_frees_the_section() {
        let state = connected(SocketAddr::from((Ipv4Addr::LOCALHOST, 9)), 3);
        let mut desk = lock(&state.pairing_desk);
        desk.reset(current_engine(&state).map(|current| current.key));
        desk.generation += 1;
        desk.busy = true;
        let generation = desk.generation;
        drop(desk);
        let job = std::thread::spawn({
            let shared = state.pairing_desk.clone();
            move || {
                let _done = Done {
                    desk: shared,
                    ticket: Ticket::Asked(generation),
                };
                panic!("the job dies");
            }
        });
        assert!(job.join().is_err());
        assert!(!lock(&state.pairing_desk).busy);
        assert!(Snapshot::read(&state, Instant::now()).local);
    }

    /// An engine on another machine, or none, is not asked anything.
    #[test]
    fn only_an_engine_on_this_machine_is_asked() {
        let state = connected(SocketAddr::from(([192, 168, 1, 30], 9000)), 1);
        assert!(!apply(&state, Action::Refresh));
        assert!(!Snapshot::read(&state, Instant::now()).local);
        let state = connected(SocketAddr::from((Ipv4Addr::LOCALHOST, 9000)), 1);
        state.stats.registered.store(false, Ordering::Relaxed);
        assert!(!apply(&state, Action::Refresh));
    }

    /// The code is a credential: whatever Studio logs while it is asked
    /// for, shown and dropped never carries it, and neither does what a
    /// view of it prints.
    #[test]
    fn the_code_is_never_logged() {
        let records = capture_logs();
        log::info!("pairing-desk capture probe");
        assert!(
            records
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("capture probe")),
            "the capture logger is installed"
        );
        let (addr, engine) = fake_engine(vec![
            list_reply(&[], 9),
            begin_reply(9),
            list_reply(&[], 9),
            withdraw_reply(true, &[], 9),
            r#"{"ok":false,"error":"nope","instance":9}"#.into(),
        ]);
        let state = connected(addr, 9);
        apply(&state, begin(&state, "tablet"));
        settled(&state);
        let shown = Snapshot::read(&state, Instant::now());
        let view = shown.code.clone().unwrap();
        // Sent back to the engine to name it, and to nothing else.
        assert!(apply(
            &state,
            Action::Withdraw {
                on: shown.shown_for.unwrap()
            }
        ));
        settled(&state);
        apply(&state, Action::Refresh);
        settled(&state);
        engine.join().unwrap();
        apply(&state, Action::Dismiss);
        tick(&state, Instant::now() + Duration::from_secs(601));

        assert!(!format!("{view:?}").contains(CODE));
        let studio_log: Vec<String> = state
            .read()
            .log
            .iter()
            .map(|entry| format!("{entry:?}"))
            .collect();
        assert!(
            !studio_log.iter().any(|line| line.contains("QWER")),
            "{studio_log:?}"
        );
        let logged = records.lock().unwrap();
        assert!(
            !logged.iter().any(|line| line.contains("QWER")),
            "{logged:?}"
        );
    }

    /// Every record `log` is given, from any test in this process.
    fn capture_logs() -> Arc<Mutex<Vec<String>>> {
        static RECORDS: std::sync::OnceLock<Arc<Mutex<Vec<String>>>> = std::sync::OnceLock::new();
        struct Capture(Arc<Mutex<Vec<String>>>);
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, record: &log::Record) {
                // Every later test logs here too: keep only what this test
                // looks for, not the whole run.
                let line = format!("{}", record.args());
                if line.contains("QWER") || line.contains("capture probe") {
                    self.0.lock().unwrap().push(line);
                }
            }
            fn flush(&self) {}
        }
        RECORDS
            .get_or_init(|| {
                let records = Arc::new(Mutex::new(Vec::new()));
                if log::set_logger(Box::leak(Box::new(Capture(records.clone())))).is_ok() {
                    log::set_max_level(log::LevelFilter::Trace);
                }
                records
            })
            .clone()
    }

    #[test]
    fn the_routed_address_comes_first_then_the_private_ones() {
        let mut addresses = vec![
            Ipv4Addr::new(100, 64, 0, 1),
            Ipv4Addr::new(172, 17, 0, 1),
            Ipv4Addr::new(192, 168, 1, 20),
        ];
        rank(&mut addresses, Some(Ipv4Addr::new(192, 168, 1, 20)));
        assert_eq!(
            addresses,
            [
                Ipv4Addr::new(192, 168, 1, 20),
                Ipv4Addr::new(172, 17, 0, 1),
                Ipv4Addr::new(100, 64, 0, 1)
            ]
        );
        assert!(
            !lan_addresses()
                .unwrap_or_default()
                .iter()
                .any(|ip| ip.is_loopback())
        );
    }

    /// Decode `qr` as a phone would see it: drawn with its quiet margin,
    /// a few pixels to a module.
    fn read_qr(qr: &Qr) -> String {
        let scale = 4;
        let side = (qr.width() + 2 * Qr::QUIET) * scale;
        let mut image = rqrr::PreparedImage::prepare_from_greyscale(side, side, |x, y| {
            let module = |p: usize| (p / scale).checked_sub(Qr::QUIET);
            match (module(x), module(y)) {
                (Some(mx), Some(my)) if qr.dark(mx, my) => 0,
                _ => 255,
            }
        });
        let grids = image.detect_grids();
        assert_eq!(grids.len(), 1, "one code");
        grids[0].decode().expect("a readable code").1
    }

    #[test]
    fn a_long_link_still_makes_a_code() {
        let link = wire::link(
            "192.168.100.200",
            65535,
            &format!("sha512:{}", "ab".repeat(64)),
            "ABCD-EFGH-JKLM",
        );
        let qr = Qr::of(&link).expect("a code");
        assert_eq!(read_qr(&qr), link);
        assert!(!qr.dark(qr.width(), 0), "outside the code is light");
    }

    #[test]
    fn which_engine_pairs() {
        assert_eq!(engine_kind(Some(true), false), Some(EngineKind::Service));
        assert_eq!(engine_kind(Some(false), true), Some(EngineKind::Player));
        assert_eq!(engine_kind(None, true), Some(EngineKind::Player));
        assert_eq!(
            engine_kind(Some(false), false),
            Some(EngineKind::Standalone)
        );
        assert_eq!(engine_kind(None, false), None);
    }
}
