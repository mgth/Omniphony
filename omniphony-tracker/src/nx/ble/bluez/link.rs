//! The tracker's BlueZ device object, followed on a D-Bus connection of its
//! own: whether its link is up, how many times it came up, and which of those
//! links a request of this process brought up.
//!
//! BlueZ's `Disconnect` is device-wide: it drops every client's link and
//! cancels a connection whoever asked for it. So a link is only released here
//! when it is shown to be this process's, and the proof has to come from
//! BlueZ itself:
//!
//! - `Connect` is sent here, followed at once by a read of `Connected` on the
//!   same connection. BlueZ handles the two in order, and answers a request
//!   it does not carry out (the link is already up: success; another client's
//!   is being made: `InProgress`) before it reads the property. A request
//!   still unanswered when the read comes back is one BlueZ is carrying out:
//!   the link it brings up is this process's. One answered at once is not,
//!   whoever's the link is (another client may have connected the device
//!   between a look at its state and the request).
//! - Every change of `Connected` is followed from the device's own signals,
//!   so a link lost and brought up again by another client, even between two
//!   looks, is a new link ([`LinkState::generation`]), not this process's.
//! - [`DeviceLink::sync`] reads `Connected` on the same connection as the
//!   signals: once it answers, every change before it has been seen. Nothing
//!   else is queued in front of it (the adapter-wide event stream can lag
//!   behind its own property reads).
//!
//! The request is never abandoned half way: until its read answers, nothing is
//! known of whose link comes up, and an unknown link is not this process's.
//!
//! Only BlueZ is believed: a signal counts only if it comes from the unique
//! name that owned `org.bluez` when the watch opened, on the device's own
//! object and interface (another client can send this connection a signal
//! directly, past every match rule), and a change of owner only from the bus
//! itself. BlueZ gone or replaced, the watch is over ([`LinkState::gone`]):
//! the caller opens another for the new one.

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use btleplug::api::Peripheral as _;
use btleplug::platform::Peripheral;
use dbus::Message;
use dbus::arg::ArgType;
use dbus::arg::{PropMap, Variant, prop_cast};
use dbus::channel::{BusType, Channel};
use tokio::sync::{mpsc, oneshot, watch};

use crate::nx::ble::stream::Frame;
use crate::nx::error::NxError;

const BLUEZ: &str = "org.bluez";
const DEVICE: &str = "org.bluez.Device1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const BUS: &str = "org.freedesktop.DBus";
const CHARACTERISTIC: &str = "org.bluez.GattCharacteristic1";
/// How long BlueZ has to answer a request's read, a [`DeviceLink::sync`] or
/// a `Disconnect` (then they fail); also how long opening the watch may take.
/// `Connect` itself has no limit: BlueZ answers it once the link is made.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// How long BlueZ has to answer `StartNotify`: it writes the device's
/// configuration descriptor first.
const START_NOTIFY_TIMEOUT: Duration = Duration::from_secs(30);

type Objects = HashMap<dbus::Path<'static>, HashMap<String, PropMap>>;

/// The object of `device`'s characteristic `uuid`, under its service
/// `service`, among BlueZ's `objects`.
fn characteristic_in(objects: &Objects, device: &str, service: &str, uuid: &str) -> Option<String> {
    let under = format!("{device}/");
    let uuid_of = |path: &str, interface: &str| {
        objects
            .get(&dbus::Path::from(path))
            .and_then(|i| i.get(interface))
            .and_then(|p| prop_cast::<String>(p, "UUID"))
            .cloned()
    };
    objects.keys().find_map(|path| {
        let found = uuid_of(path, CHARACTERISTIC)?;
        let (parent, _) = path.rsplit_once('/')?;
        let parent_uuid = uuid_of(parent, "org.bluez.GattService1")?;
        (path.starts_with(&under)
            && found.eq_ignore_ascii_case(uuid)
            && parent_uuid.eq_ignore_ascii_case(service))
        .then(|| path.to_string())
    })
}

/// This process's registration for a characteristic's notifications, made
/// on a bus connection of its own. Dropped, the connection closes and BlueZ
/// drops the registration with it: this one alone. A `StopNotify` is never
/// sent, since BlueZ's would also close a socket another client acquired
/// (`AcquireNotify`); a start refused or never answered is released the
/// same way, by the drop.
pub struct Registration {
    _bus: BluezBus,
}

impl Registration {
    fn start(device: &str, service: &str, uuid: &str) -> Result<Self, NxError> {
        let mut bus = BluezBus::open(&[])?;
        let list = Message::new_method_call(BLUEZ, "/", OBJECT_MANAGER, "GetManagedObjects")
            .map_err(NxError::Bus)?;
        let listed = bus.call(list)?;
        if listed.sender().as_deref() != Some(&*bus.owner) {
            return Err(NxError::Bus(
                "BlueZ's objects listed by another client".into(),
            ));
        }
        let objects: Objects = listed.read1().map_err(|e| NxError::Bus(e.to_string()))?;
        let at = characteristic_in(&objects, device, service, uuid)
            .ok_or(NxError::MissingCharacteristic("a015 (orientation)"))?;
        let start = Message::new_method_call(BLUEZ, at, CHARACTERISTIC, "StartNotify")
            .map_err(NxError::Bus)?;
        bus.channel
            .send_with_reply_and_block(start, START_NOTIFY_TIMEOUT)
            .map_err(|e| {
                let what = format!(
                    "StartNotify: {} ({})",
                    e.message().unwrap_or_default(),
                    e.name().unwrap_or_default()
                );
                NxError::Bt(btleplug::Error::Other(what.into()))
            })?;
        Ok(Self { _bus: bus })
    }
}

/// What is known of the device's link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkState {
    pub connected: bool,
    /// How many times the link came up since the watch began: a link is
    /// known by the generation it came up in.
    pub generation: u64,
    /// The generation a request of this process brought up.
    pub ours: Option<u64>,
    /// BlueZ is making the link for a request of this process.
    pub pending: bool,
    /// The device's object, or BlueZ, is gone: its link with it.
    pub gone: bool,
    /// The watch's own bus connection broke: nothing more is known of the
    /// link, which may still be up.
    pub closed: bool,
    /// How many requests of this process BlueZ took and then failed.
    pub failures: u64,
}

impl LinkState {
    /// Whether the link is up, in generation `generation`.
    pub fn holds(&self, generation: u64) -> bool {
        self.connected && !self.gone && !self.closed && self.generation == generation
    }

    /// Whether the link up now is one a request of this process brought up.
    pub fn ours_up(&self) -> bool {
        self.ours.is_some_and(|g| self.holds(g))
    }
}

/// How BlueZ took a request for the link ([`DeviceLink::request`]).
#[derive(Debug)]
pub enum Started {
    /// BlueZ is making the link for this request: it is this process's.
    Pending,
    /// The link was up already, whoever's it is.
    Up,
    /// Another client's request is being carried out.
    Elsewhere,
    /// Refused.
    Refused(btleplug::Error),
    /// BlueZ did not answer in time: whose link comes up is unknown, and so
    /// not this process's.
    Unknown,
}

/// The watch of one device; clones share it. Its thread ends with the last.
#[derive(Clone)]
pub struct DeviceLink {
    inner: Arc<Inner>,
}

struct Inner {
    /// The device's object.
    path: String,
    commands: Sender<Command>,
    /// Wakes the thread for a command: it sleeps on the bus otherwise.
    wake: UnixStream,
    state: watch::Receiver<LinkState>,
    /// Why the last request BlueZ took failed, until it is read.
    failure: Arc<Mutex<Option<btleplug::Error>>>,
}

enum Command {
    Request(oneshot::Sender<Started>),
    /// Send the notifications of the characteristic with this UUID, under
    /// the service with that one.
    Frames {
        service: String,
        uuid: String,
        frames: mpsc::Sender<Frame>,
        ready: oneshot::Sender<()>,
    },
    Disconnect(oneshot::Sender<Result<(), btleplug::Error>>),
    Sync(oneshot::Sender<Result<LinkState, NxError>>),
}

impl DeviceLink {
    /// Follow `target` from now on. (The adapter is the WinRT backend's
    /// business: BlueZ's device object says all.)
    pub async fn open(
        _adapter: &btleplug::platform::Adapter,
        target: &Peripheral,
    ) -> Result<Self, NxError> {
        let path = format!("/org/bluez/{}", target.id());
        let watched = path.clone();
        let (commands, inbox) = std::sync::mpsc::channel();
        let (opened, opening) = oneshot::channel();
        let failure = Arc::new(Mutex::new(None));
        let failed = Arc::clone(&failure);
        let (wake, woken) = UnixStream::pair().map_err(NxError::Output)?;
        for end in [&wake, &woken] {
            end.set_nonblocking(true).map_err(NxError::Output)?;
        }
        std::thread::Builder::new()
            .name("bluez-device".into())
            .spawn(move || match Watcher::open(watched, failed) {
                Ok((watcher, state)) => {
                    let _ = opened.send(Ok(state));
                    watcher.run(inbox, woken);
                }
                Err(e) => {
                    let _ = opened.send(Err(e));
                }
            })
            .map_err(NxError::Output)?;
        let state = match tokio::time::timeout(REPLY_TIMEOUT * 2, opening).await {
            Ok(Ok(opened)) => opened?,
            Ok(Err(_)) => return Err(NxError::Bus("the device watch ended".into())),
            Err(_) => return Err(NxError::Bus("BlueZ did not answer in time".into())),
        };
        Ok(Self {
            inner: Arc::new(Inner {
                path,
                commands,
                wake,
                state,
                failure,
            }),
        })
    }

    /// What is known now, from the signals seen so far.
    pub fn state(&self) -> LinkState {
        *self.inner.state.borrow()
    }

    /// Resolves when the state changes.
    pub fn changes(&self) -> watch::Receiver<LinkState> {
        self.inner.state.clone()
    }

    /// Why the last request BlueZ took then failed, once.
    pub fn take_failure(&self) -> Option<btleplug::Error> {
        self.inner
            .failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    async fn ask<T>(&self, command: impl FnOnce(oneshot::Sender<T>) -> Command) -> Option<T> {
        let (tx, rx) = oneshot::channel();
        self.inner.commands.send(command(tx)).ok()?;
        // A full pipe already wakes it.
        let _ = (&self.inner.wake).write(&[1]);
        rx.await.ok()
    }

    /// Ask BlueZ for the link, and learn whose it will be. Never abandoned
    /// half way (see the module's notes); bounded by BlueZ's answer to a
    /// read.
    pub async fn request(&self) -> Started {
        self.ask(Command::Request).await.unwrap_or(Started::Unknown)
    }

    /// BlueZ's device-wide `Disconnect`: also cancels a connection being made.
    pub async fn disconnect(&self) -> Result<(), NxError> {
        match self.ask(Command::Disconnect).await {
            Some(result) => Ok(result?),
            None => Err(NxError::Bus("the device watch ended".into())),
        }
    }

    /// The state once every change BlueZ signalled before now is seen.
    pub async fn sync(&self) -> Result<LinkState, NxError> {
        self.ask(Command::Sync)
            .await
            .unwrap_or_else(|| Err(NxError::Bus("the device watch ended".into())))
    }

    /// Register for the notifications of the device's characteristic `uuid`
    /// under service `service` ([`Registration`]). Dropped before it is
    /// done (a shutdown), the registration made meanwhile is dropped too.
    pub async fn register(
        &self,
        service: uuid::Uuid,
        uuid: uuid::Uuid,
    ) -> Result<Registration, NxError> {
        let device = self.inner.path.clone();
        tokio::task::spawn_blocking(move || {
            Registration::start(&device, &service.to_string(), &uuid.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(NxError::Bus(e.to_string())))
    }

    /// The notifications of the device's characteristic `uuid`, as BlueZ
    /// sends them (to this watch's connection, checked like its other
    /// signals), the characteristic `uuid` of service `service`. Replaces
    /// the stream asked for before. Ends with the watch; looked up again
    /// while BlueZ does not list it. A notification that finds the stream
    /// full is dropped.
    ///
    /// Notifications are only taken once the characteristic is found: the
    /// second half answers then, so that what makes the device notify (a
    /// start command) is sent after, and none is lost. It fails if the
    /// stream ends first.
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
        let (ready, found) = oneshot::channel();
        let asked = Command::Frames {
            service: service.to_string(),
            uuid: uuid.to_string(),
            frames,
            ready,
        };
        if self.inner.commands.send(asked).is_ok() {
            let _ = (&self.inner.wake).write(&[1]);
        }
        (futures::stream::poll_fn(move |cx| rx.poll_recv(cx)), found)
    }
}

/// A private connection to the system bus that believes only BlueZ: the
/// unique name that owned `org.bluez` when it opened. Another client can send
/// it a signal directly, past every match rule, under any well-known name it
/// claims; only the bus daemon tells who sent a message, and who owns a name.
pub(super) struct BluezBus {
    pub channel: Channel,
    pub owner: String,
}

impl BluezBus {
    /// Open, add `rules` and one for BlueZ's owner changes, then learn the
    /// owner: a change from then on is seen.
    pub fn open(rules: &[String]) -> Result<Self, NxError> {
        let failed = |e: dbus::Error| NxError::Bus(e.to_string());
        let mut channel = Channel::get_private(BusType::System).map_err(failed)?;
        channel.set_watch_enabled(true);
        let owners =
            format!("type='signal',sender='{BUS}',member='NameOwnerChanged',arg0='{BLUEZ}'");
        for rule in rules.iter().chain([&owners]) {
            let add = Message::new_method_call(BUS, "/org/freedesktop/DBus", BUS, "AddMatch")
                .map_err(NxError::Bus)?
                .append1(rule);
            channel
                .send_with_reply_and_block(add, REPLY_TIMEOUT)
                .map_err(failed)?;
        }
        let ask = Message::new_method_call(BUS, "/org/freedesktop/DBus", BUS, "GetNameOwner")
            .map_err(NxError::Bus)?
            .append1(BLUEZ);
        let owner = channel
            .send_with_reply_and_block(ask, REPLY_TIMEOUT)
            .map_err(failed)?
            .read1::<String>()
            .map_err(|e| NxError::Bus(e.to_string()))?;
        Ok(Self { channel, owner })
    }

    /// A call, answered within [`REPLY_TIMEOUT`].
    pub fn call(&mut self, message: Message) -> Result<Message, NxError> {
        self.channel
            .send_with_reply_and_block(message, REPLY_TIMEOUT)
            .map_err(|e| NxError::Bus(e.to_string()))
    }

    /// Whether `message` is BlueZ's signal `member` on `interface` at a path
    /// `at` accepts.
    pub fn bluez_signal(
        &self,
        message: &Message,
        interface: &str,
        member: &str,
        at: impl FnOnce(&str) -> bool,
    ) -> bool {
        message.msg_type() == dbus::MessageType::Signal
            && message.sender().as_deref() == Some(&*self.owner)
            && message.interface().as_deref() == Some(interface)
            && message.member().as_deref() == Some(member)
            && message.path().is_some_and(|p| at(&p))
    }

    /// Whether `message` is the bus saying BlueZ left or was replaced.
    pub fn owner_left(&self, message: &Message) -> bool {
        message.msg_type() == dbus::MessageType::Signal
            && message.sender().as_deref() == Some(BUS)
            && message.path().as_deref() == Some("/org/freedesktop/DBus")
            && message.interface().as_deref() == Some(BUS)
            && message.member().as_deref() == Some("NameOwnerChanged")
            && message
                .read3::<&str, &str, &str>()
                .is_ok_and(|(name, _, new)| name == BLUEZ && new != self.owner)
    }
}

/// Where a characteristic's notifications go.
struct Notify {
    /// The UUIDs of its service and its own.
    service: String,
    uuid: String,
    /// Its object, once found.
    path: Option<String>,
    frames: mpsc::Sender<Frame>,
    /// Answered once its object is found.
    ready: Option<oneshot::Sender<()>>,
    /// Which lookup of BlueZ's objects is this stream's: an answer to an
    /// earlier stream's is not.
    lookup: u64,
    /// When to look it up again, after a lookup that failed or found none.
    retry_at: Option<Instant>,
}

/// How long after a failed lookup of the characteristic it is looked up
/// again: until found, or the stream is dropped.
const LOOKUP_RETRY: Duration = Duration::from_secs(1);

/// The `Value` of a characteristic's `PropertiesChanged`, decoded alone: no
/// map of the other properties is built for each notification.
fn notified_value(message: &Message) -> Option<Vec<u8>> {
    let mut args = message.iter_init();
    if args.read::<&str>().ok()? != CHARACTERISTIC {
        return None;
    }
    let mut changed = args.recurse(ArgType::Array)?;
    loop {
        let mut entry = changed.recurse(ArgType::DictEntry)?;
        if entry.read::<&str>().ok()? == "Value" {
            return entry.recurse(ArgType::Variant)?.get::<Vec<u8>>();
        }
        if !changed.next() {
            return None;
        }
    }
}

/// The thread's side: the connection, and what is waited for on it.
struct Watcher {
    bus: BluezBus,
    path: String,
    /// Where the poses go, once the characteristic is found
    /// ([`DeviceLink::frames`]).
    notify: Option<Notify>,
    /// The number of the last lookup of the characteristic.
    lookups: u64,
    state: LinkState,
    publish: watch::Sender<LinkState>,
    failure: Arc<Mutex<Option<btleplug::Error>>>,
    request: Request,
    /// Calls sent and not answered yet, by serial, with when they were sent.
    waiting: HashMap<u32, (Instant, Waiter)>,
}

enum Request {
    Idle,
    /// `Connect` and the read after it are sent.
    Asked {
        connect: u32,
        answer: Option<Result<(), btleplug::Error>>,
        reply: oneshot::Sender<Started>,
    },
    /// BlueZ is carrying the request out.
    Pending {
        connect: u32,
    },
    /// BlueZ answered the request with success before its link was signalled
    /// up (BlueZ 5.66 to 5.72 may never signal it): `Connected` is read to
    /// learn whether, and in which generation, it is up.
    Confirming,
}

enum Waiter {
    /// The answer to `Connect`: handled by [`Request`].
    Connect,
    /// The read that follows `Connect`.
    RequestRead,
    /// The read after a success with no link seen ([`Request::Confirming`]).
    ConfirmRead,
    Disconnect(oneshot::Sender<Result<(), btleplug::Error>>),
    Sync(oneshot::Sender<Result<LinkState, NxError>>),
    /// BlueZ's objects, to find the characteristic notified ([`Notify`]),
    /// for its lookup with this number.
    Objects(u64),
}

impl Watcher {
    fn open(
        path: String,
        failure: Arc<Mutex<Option<btleplug::Error>>>,
    ) -> Result<(Self, watch::Receiver<LinkState>), NxError> {
        // Signals before the first read: a change between the two is seen.
        // The device's own properties and its characteristics' (the poses).
        let mut bus = BluezBus::open(&[
            format!(
                "type='signal',sender='{BLUEZ}',path_namespace='{path}',interface='{PROPERTIES}',member='PropertiesChanged'"
            ),
            format!(
                "type='signal',sender='{BLUEZ}',interface='{OBJECT_MANAGER}',member='InterfacesRemoved',arg0path='{path}'"
            ),
        ])?;
        let read = bus.call(read_connected(&path)?)?;
        let connected = read
            .read1::<Variant<bool>>()
            .map_err(|e| NxError::Bus(e.to_string()))?
            .0;
        let state = LinkState {
            connected,
            ..LinkState::default()
        };
        let (publish, receiver) = watch::channel(state);
        let watcher = Self {
            bus,
            path,
            notify: None,
            lookups: 0,
            state,
            publish,
            failure,
            request: Request::Idle,
            waiting: HashMap::new(),
        };
        // Signals that came with the read are handled by the loop.
        Ok((watcher, receiver))
    }

    /// Until the last handle goes: sleeps on the bus and the wake-up pipe,
    /// or until the next answer is overdue.
    fn run(mut self, inbox: Receiver<Command>, mut woken: UnixStream) {
        let bus = self.bus.channel.watch().fd;
        loop {
            loop {
                match inbox.try_recv() {
                    Ok(command) => self.command(command),
                    Err(TryRecvError::Empty) => break,
                    // The last handle is gone.
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            self.bus.channel.flush();
            if self.bus.channel.read_write(Some(Duration::ZERO)).is_err() {
                self.notify = None;
                self.state.closed = true;
                self.state.pending = false;
                self.request = Request::Idle;
                self.publish();
                self.fail_all();
                // Answer what comes, until the last handle goes.
                while let Ok(command) = inbox.recv() {
                    self.command(command);
                    self.fail_all();
                    // No notification comes any more: the stream ends.
                    self.notify = None;
                }
                return;
            }
            while let Some(message) = self.bus.channel.pop_message() {
                self.message(message);
            }
            self.expire();
            self.publish();
            let timeout = self.next_deadline().map_or(-1, |due| {
                let left = due.saturating_duration_since(Instant::now());
                // Rounded up: woken before it, the wait would only spin.
                left.as_millis().min(i32::MAX as u128) as i32 + 1
            });
            let mut fds = [
                libc::pollfd {
                    fd: bus,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: woken.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: two valid descriptors, kept open for the call.
            unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
            let mut drained = [0_u8; 64];
            while matches!(woken.read(&mut drained), Ok(n) if n > 0) {}
        }
    }

    /// When the oldest answer still awaited (but `Connect`'s) is overdue.
    fn next_deadline(&self) -> Option<Instant> {
        let retry = self.notify.as_ref().and_then(|n| n.retry_at);
        self.waiting
            .values()
            .filter(|(_, waiter)| !matches!(waiter, Waiter::Connect))
            .map(|(sent, _)| *sent + REPLY_TIMEOUT)
            .chain(retry)
            .min()
    }

    /// Fail the calls BlueZ did not answer in time. Their answers, if they
    /// come, are ignored.
    fn expire(&mut self) {
        let now = Instant::now();
        if self
            .notify
            .as_ref()
            .and_then(|n| n.retry_at)
            .is_some_and(|at| now >= at)
        {
            self.look_up();
        }
        let overdue: Vec<u32> = self
            .waiting
            .iter()
            .filter(|(_, (sent, waiter))| {
                !matches!(waiter, Waiter::Connect) && now >= *sent + REPLY_TIMEOUT
            })
            .map(|(serial, _)| *serial)
            .collect();
        for serial in overdue {
            let Some((_, waiter)) = self.waiting.remove(&serial) else {
                continue;
            };
            match waiter {
                Waiter::Connect => {}
                // Not found in time: the stream ends.
                Waiter::Objects(lookup) => self.lookup_failed(lookup),
                Waiter::RequestRead => self.request_read(None),
                Waiter::ConfirmRead => self.confirmed(),
                Waiter::Disconnect(reply) => {
                    self.publish();
                    let _ = reply.send(Err(btleplug::Error::TimedOut(REPLY_TIMEOUT)));
                }
                Waiter::Sync(reply) => {
                    self.publish();
                    let _ = reply.send(Err(NxError::Bus("BlueZ did not answer in time".into())));
                }
            }
        }
    }

    /// Make the state known. Also done before any answer goes out, so that a
    /// caller that has its answer sees the state it was given in.
    fn publish(&self) {
        self.publish.send_if_modified(|published| {
            let changed = *published != self.state;
            *published = self.state;
            changed
        });
    }

    fn send(&mut self, message: Message, waiter: Waiter) -> bool {
        match self.bus.channel.send(message) {
            Ok(serial) => {
                self.waiting.insert(serial, (Instant::now(), waiter));
                true
            }
            Err(()) => false,
        }
    }

    fn command(&mut self, command: Command) {
        // Over: whatever answers now is another BlueZ's, or another device's.
        // Nothing is sent.
        if self.state.gone {
            match command {
                Command::Request(reply) => {
                    let _ = reply.send(Started::Unknown);
                }
                Command::Disconnect(reply) => {
                    let _ = reply.send(Err(btleplug::Error::DeviceNotFound));
                }
                Command::Sync(reply) => {
                    let _ = reply.send(Ok(self.state));
                }
                // Dropped: the stream ends.
                Command::Frames { .. } => {}
            }
            return;
        }
        match command {
            Command::Request(reply) => {
                match self.request {
                    // BlueZ is still carrying out the one asked for before:
                    // asking again would only lose track of it.
                    Request::Pending { .. } => {
                        let _ = reply.send(Started::Pending);
                        return;
                    }
                    // One request at a time; its caller has the answer.
                    Request::Asked { .. } | Request::Confirming => {
                        let _ = reply.send(Started::Unknown);
                        return;
                    }
                    Request::Idle => {}
                }
                // What an earlier request ended with is not this one's.
                *self.failure.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let Ok(connect) = Message::new_method_call(BLUEZ, &*self.path, DEVICE, "Connect")
                else {
                    let _ = reply.send(Started::Unknown);
                    return;
                };
                let Ok(read) = read_connected(&self.path) else {
                    let _ = reply.send(Started::Unknown);
                    return;
                };
                let Ok(serial) = self.bus.channel.send(connect) else {
                    let _ = reply.send(Started::Unknown);
                    return;
                };
                self.waiting
                    .insert(serial, (Instant::now(), Waiter::Connect));
                if !self.send(read, Waiter::RequestRead) {
                    let _ = reply.send(Started::Unknown);
                    return;
                }
                self.request = Request::Asked {
                    connect: serial,
                    answer: None,
                    reply,
                };
            }
            // A send that fails drops the reply: its caller hears the watch
            // is over.
            Command::Disconnect(reply) => {
                match Message::new_method_call(BLUEZ, &*self.path, DEVICE, "Disconnect") {
                    Ok(message) => {
                        self.send(message, Waiter::Disconnect(reply));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(btleplug::Error::Other(e.into())));
                    }
                }
            }
            Command::Frames {
                service,
                uuid,
                frames,
                ready,
            } => {
                self.notify = Some(Notify {
                    service,
                    uuid,
                    path: None,
                    frames,
                    ready: Some(ready),
                    lookup: 0,
                    retry_at: None,
                });
                self.look_up();
            }
            Command::Sync(reply) => match read_connected(&self.path) {
                Ok(read) => {
                    self.send(read, Waiter::Sync(reply));
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                }
            },
        }
    }

    fn message(&mut self, mut message: Message) {
        match message.msg_type() {
            dbus::MessageType::Signal => self.signal(&message),
            // Every call here is BlueZ's to answer, or the bus's to refuse.
            dbus::MessageType::MethodReturn | dbus::MessageType::Error
                if message
                    .sender()
                    .is_some_and(|s| *s == *self.bus.owner || &*s == BUS) =>
            {
                let Some(serial) = message.get_reply_serial() else {
                    return;
                };
                if let Some((_, waiter)) = self.waiting.remove(&serial) {
                    self.answer(waiter, serial, &mut message);
                }
            }
            _ => {}
        }
    }

    /// A signal, if it is BlueZ's on this device (or the bus's on BlueZ).
    fn signal(&mut self, message: &Message) {
        // A pose: the most frequent, so looked for first, and decoded alone.
        if let Some(notify) = &self.notify
            && let Some(at) = &notify.path
            && self
                .bus
                .bluez_signal(message, PROPERTIES, "PropertiesChanged", |p| p == at)
        {
            if let Some(bytes) = notified_value(message)
                && let Err(mpsc::error::TrySendError::Closed(_)) =
                    notify.frames.try_send(Frame { bytes })
            {
                self.notify = None;
            }
            return;
        }
        let sender = message.sender();
        let from_bluez = sender.as_deref() == Some(&*self.bus.owner);
        let path = message.path();
        let path = path.as_deref();
        let interface = message.interface();
        let interface = interface.as_deref();
        match message.member().as_deref() {
            Some("PropertiesChanged")
                if from_bluez && path == Some(&*self.path) && interface == Some(PROPERTIES) =>
            {
                let Ok((interface, changed, _)) = message.read3::<&str, PropMap, Vec<String>>()
                else {
                    return;
                };
                if interface == DEVICE
                    && let Some(&connected) = prop_cast::<bool>(&changed, "Connected")
                {
                    self.connected(connected);
                }
            }
            // The device's object, from BlueZ's object manager.
            Some("InterfacesRemoved")
                if from_bluez && path == Some("/") && interface == Some(OBJECT_MANAGER) =>
            {
                if let Ok((object, interfaces)) = message.read2::<dbus::Path, Vec<String>>()
                    && *object == *self.path
                    && interfaces.iter().any(|i| i == DEVICE)
                {
                    self.gone();
                }
            }
            // BlueZ left or was replaced: only the bus says so.
            Some("NameOwnerChanged") if self.bus.owner_left(message) => self.gone(),
            _ => {}
        }
    }

    /// The link is (still) up or down, as BlueZ said.
    fn connected(&mut self, connected: bool) {
        if connected && !self.state.connected {
            self.state.generation += 1;
            match self.request {
                Request::Pending { .. } => self.state.ours = Some(self.state.generation),
                // The first link up since the success is the request's; the
                // read confirming it is no longer needed.
                Request::Confirming => {
                    self.state.ours = Some(self.state.generation);
                    self.request = Request::Idle;
                    self.state.pending = false;
                }
                _ => {}
            }
        }
        // A link down while a success is being confirmed: the link that
        // request brought up, seen or not, is gone, and one up after it is
        // another client's (the confirming read, answered later, no longer
        // claims it). The request ended without a link, as a failed one:
        // its waiter asks again soon.
        if !connected && matches!(self.request, Request::Confirming) {
            self.request = Request::Idle;
            self.state.pending = false;
            self.state.failures += 1;
            *self.failure.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(btleplug::Error::NotConnected);
        }
        self.state.connected = connected;
    }

    fn gone(&mut self) {
        // The poses end with it.
        self.notify = None;
        self.state.gone = true;
        self.state.connected = false;
        self.state.pending = false;
        self.request = Request::Idle;
    }

    /// Every caller is told the watch is over.
    fn fail_all(&mut self) {
        for (_, (_, waiter)) in self.waiting.drain() {
            match waiter {
                Waiter::Disconnect(reply) => {
                    let _ = reply.send(Err(btleplug::Error::NotConnected));
                }
                Waiter::Sync(reply) => {
                    let _ = reply.send(Err(NxError::Bus("the bus connection closed".into())));
                }
                Waiter::Connect
                | Waiter::RequestRead
                | Waiter::ConfirmRead
                | Waiter::Objects(_) => {}
            }
        }
        if let Request::Asked { reply, .. } = std::mem::replace(&mut self.request, Request::Idle) {
            let _ = reply.send(Started::Unknown);
        }
    }

    /// What a read of `Connected` says, applied: `None` if it failed. An
    /// object that does not exist is a device gone.
    fn read(&mut self, message: &mut Message) -> Option<bool> {
        if let Err(e) = message.as_result() {
            if e.name() == Some("org.freedesktop.DBus.Error.UnknownObject") {
                self.gone();
                return Some(false);
            }
            return None;
        }
        let connected = message.read1::<Variant<bool>>().ok()?.0;
        // A change missed between two signals (there should be none).
        self.connected(connected);
        Some(connected)
    }

    fn answer(&mut self, waiter: Waiter, serial: u32, message: &mut Message) {
        match waiter {
            Waiter::Connect => self.connect_answered(serial, message),
            Waiter::Objects(lookup) => self.objects(lookup, message),
            Waiter::RequestRead => {
                let connected = self.read(message);
                self.request_read(connected);
            }
            Waiter::ConfirmRead => {
                self.read(message);
                self.confirmed();
            }
            Waiter::Disconnect(reply) => {
                self.publish();
                let _ = reply.send(result(message));
            }
            Waiter::Sync(reply) => {
                let answer = match self.read(message) {
                    Some(_) => Ok(self.state),
                    None => Err(NxError::Bus(match message.as_result() {
                        Err(e) => format!("reading the device's state failed: {e}"),
                        Ok(_) => "the device's state is unreadable".into(),
                    })),
                };
                self.publish();
                let _ = reply.send(answer);
            }
        }
    }

    /// The read after a request answered (`None`: failed or overdue): whose
    /// the link will be.
    fn request_read(&mut self, connected: Option<bool>) {
        let Request::Asked {
            connect,
            answer,
            reply,
        } = std::mem::replace(&mut self.request, Request::Idle)
        else {
            return;
        };
        let started = match (answer, connected) {
            (Some(Ok(())), _) => Started::Up,
            (Some(Err(e)), _) if is_named(&e, "org.bluez.Error.AlreadyConnected") => Started::Up,
            (Some(Err(e)), _) if is_busy(&e) => Started::Elsewhere,
            (Some(Err(e)), _) => Started::Refused(e),
            // Unanswered, and the link still down: BlueZ is making
            // it for this request.
            (None, Some(false)) if !self.state.gone => {
                self.request = Request::Pending { connect };
                self.state.pending = true;
                Started::Pending
            }
            // Up without an answer, or the read failed: unknown. Its
            // answer, when it comes, is ignored.
            (None, _) => Started::Unknown,
        };
        self.publish();
        let _ = reply.send(started);
    }

    fn connect_answered(&mut self, serial: u32, message: &mut Message) {
        match &mut self.request {
            Request::Asked {
                connect, answer, ..
            } if *connect == serial => *answer = Some(result(message)),
            Request::Pending { connect } if *connect == serial => {
                let answered = result(message);
                self.request = Request::Idle;
                self.state.pending = false;
                match answered {
                    // Up for this request, even if its signal is missed.
                    Ok(()) if self.state.connected && self.state.ours.is_none() => {
                        self.state.ours = Some(self.state.generation);
                    }
                    Ok(()) if self.state.connected => {}
                    // Up, and not signalled yet (or ever): BlueZ is asked,
                    // still pending meanwhile.
                    Ok(()) => {
                        if let Ok(read) = read_connected(&self.path)
                            && self.send(read, Waiter::ConfirmRead)
                        {
                            self.request = Request::Confirming;
                            self.state.pending = true;
                        }
                    }
                    Err(e) => {
                        self.state.failures += 1;
                        *self.failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                    }
                }
            }
            // An answer nobody waits for any more.
            _ => {}
        }
    }
}

impl Watcher {
    /// Ask BlueZ for its objects, to find the stream's characteristic.
    fn look_up(&mut self) {
        self.lookups += 1;
        let lookup = self.lookups;
        let Some(notify) = &mut self.notify else {
            return;
        };
        notify.lookup = lookup;
        notify.retry_at = None;
        let objects = Message::new_method_call(BLUEZ, "/", OBJECT_MANAGER, "GetManagedObjects");
        if !objects.is_ok_and(|m| self.send(m, Waiter::Objects(lookup))) {
            self.lookup_failed(lookup);
        }
    }

    /// Lookup `lookup` failed or found nothing: looked up again in a while,
    /// unless the stream was dropped or a newer lookup is this stream's.
    fn lookup_failed(&mut self, lookup: u64) {
        let Some(notify) = &mut self.notify else {
            return;
        };
        if notify.lookup != lookup || notify.path.is_some() {
            return;
        }
        if notify.frames.is_closed() {
            self.notify = None;
        } else {
            notify.retry_at = Some(Instant::now() + LOOKUP_RETRY);
        }
    }

    /// BlueZ's objects: the characteristic notified is the device's one with
    /// the UUID asked for, under the service asked for.
    fn objects(&mut self, lookup: u64, message: &Message) {
        let Some(notify) = &mut self.notify else {
            return;
        };
        if notify.lookup != lookup {
            return;
        }
        let found = message.read1::<Objects>().ok().and_then(|objects| {
            characteristic_in(&objects, &self.path, &notify.service, &notify.uuid)
        });
        match found {
            Some(path) => {
                notify.path = Some(path);
                if let Some(ready) = notify.ready.take() {
                    let _ = ready.send(());
                }
            }
            None => self.lookup_failed(lookup),
        }
    }

    /// The read after a success with no link seen answered, failed or is
    /// overdue. Up, it is the link the request brought up; unknown, it is not
    /// shown to be.
    fn confirmed(&mut self) {
        // `read` applied what it said: a link it found up is this request's.
        if !matches!(self.request, Request::Confirming) {
            return;
        }
        self.request = Request::Idle;
        self.state.pending = false;
    }
}

fn read_connected(path: &str) -> Result<Message, NxError> {
    Ok(Message::new_method_call(BLUEZ, path, PROPERTIES, "Get")
        .map_err(NxError::Bus)?
        .append2(DEVICE, "Connected"))
}

/// A reply as btleplug reports BlueZ's errors.
fn result(message: &mut Message) -> Result<(), btleplug::Error> {
    match message.as_result() {
        Ok(_) => Ok(()),
        Err(e) => Err(btleplug::Error::from(
            bluez_async::BluetoothError::DbusError(e),
        )),
    }
}

/// Whether `error` is BlueZ's error `name`.
fn is_named(error: &btleplug::Error, name: &str) -> bool {
    format!("{error} {error:?}").contains(name)
}

/// Whether BlueZ refused a request because another is being carried out:
/// `InProgress`, or (BlueZ 5.66 to 5.72, for an LE link) `Failed` with
/// `EALREADY`'s message.
fn is_busy(error: &btleplug::Error) -> bool {
    is_named(error, "org.bluez.Error.InProgress")
        || (is_named(error, "org.bluez.Error.Failed")
            && is_named(error, "Operation already in progress"))
}

#[cfg(test)]
mod tests {
    use super::LinkState;

    #[test]
    fn a_link_is_ours_only_in_the_generation_our_request_brought_up() {
        let up = |generation, ours| LinkState {
            connected: true,
            generation,
            ours,
            ..LinkState::default()
        };
        assert!(up(1, Some(1)).ours_up());
        // Lost, and up again for another client.
        assert!(!up(2, Some(1)).ours_up());
        assert!(!up(1, None).ours_up());
        assert!(
            !LinkState {
                connected: false,
                ..up(1, Some(1))
            }
            .ours_up()
        );
        assert!(
            !LinkState {
                gone: true,
                ..up(1, Some(1))
            }
            .ours_up()
        );
        assert!(up(3, None).holds(3) && !up(3, None).holds(2));
    }
}
