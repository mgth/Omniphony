//! A simulated BlueZ on a private D-Bus bus: adapters, devices and the Nx
//! GATT services, as far as the helper uses them. The helper under test is
//! the real binary; only its system bus address is redirected.
//!
//! What it models on purpose, because the helper depends on it:
//! - a device is listed from a cache whether or not it is awake; only one heard
//!   by a running discovery has an RSSI;
//! - `Connect` stays pending until the device wakes; another request meanwhile
//!   gets `InProgress`; a pending one outlives its client's reply timeout;
//! - `Disconnect` is device-wide: it drops every client's link, and cancels a
//!   pending connection whoever asked for it;
//! - discovery and notifications are per client, released when it leaves.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use dbus::Message;
use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::Connection;
use dbus::channel::{Channel, Sender as _};

const SERVICE: &str = "0000a010-5761-7665-7341-7564696f4c74";
const WRITE: &str = "0000a011-5761-7665-7341-7564696f4c74";
const NOTIFY: &str = "0000a015-5761-7665-7341-7564696f4c74";
const BATTERY_SERVICE: &str = "0000180f-0000-1000-8000-00805f9b34fb";
const BATTERY: &str = "00002a19-0000-1000-8000-00805f9b34fb";
/// (service node, service UUID, characteristic node, UUID, flags)
const CHARS: [(&str, &str, &str, &str, &[&str]); 3] = [
    ("service0010", SERVICE, "char0011", WRITE, &["write"]),
    ("service0010", SERVICE, "char0015", NOTIFY, &["notify"]),
    (
        "service0020",
        BATTERY_SERVICE,
        "char0021",
        BATTERY,
        &["read"],
    ),
];

/// Time a connection to an awake device takes.
const CONNECT_TIME: Duration = Duration::from_millis(100);
/// Pose period of a streaming device (50 Hz).
const FRAME: Duration = Duration::from_millis(20);

pub type Refusal = (&'static str, &'static str);
pub const AUTH_REJECTED: Refusal = (
    "org.bluez.Error.AuthenticationRejected",
    "Authentication Rejected",
);
pub const ABORTED: Refusal = ("org.bluez.Error.Failed", "le-connection-abort-by-local");
pub const NOT_AUTHORIZED: Refusal = ("org.bluez.Error.NotAuthorized", "Not Authorized");

#[derive(Default)]
pub struct Device {
    pub address: String,
    /// The name it advertises.
    pub name: String,
    /// The alias the user gave it.
    pub alias: Option<String>,
    /// Advertising and connectable (else asleep: cached only).
    pub awake: bool,
    /// Listed only once discovery has run this long.
    pub found_after: Option<Duration>,
    /// Listed, but its object is gone when read.
    pub ghost: bool,
    pub refuse_connect: Option<Refusal>,
    /// Its services show only from then on (still being resolved before).
    pub services_after: Option<Instant>,
    /// The battery service shows, and the resolution ends, only from then
    /// on: BlueZ lists the services as it finds them.
    pub battery_service_after: Option<Instant>,
    /// The services are never resolved.
    pub unresolved: bool,
    /// Another client connects it just before the next `Connect` is handled.
    pub raced: bool,
    /// Refuse this many `StartNotify` calls (`u32::MAX`: all).
    pub refuse_notify: u32,
    /// Refuse this many `Disconnect` calls, the link staying up.
    pub refuse_disconnect: u32,
    /// Never answer this many `Disconnect` calls, the link staying up.
    pub ignore_disconnect: u32,
    /// A refused `Disconnect` comes with a `flicker`: the tracker woke
    /// meanwhile, and was reached but not held.
    pub flicker_on_refusal: bool,
    /// How long subscribing takes.
    pub notify_delay: Duration,
    /// How long a command's acknowledgement takes.
    pub ack_delay: Duration,
    /// How long a start / stop command takes to take effect.
    pub apply_delay: Duration,
    /// Acknowledge a stop command without obeying it.
    pub ignore_stop: bool,
    /// The link falls as the next command is written, and the write fails
    /// with it.
    pub drop_on_write: bool,
    /// How long reading the battery takes, and what it says.
    pub battery_delay: Duration,
    pub battery: u8,
    pub connected: bool,
    /// Set: the link is lost (out of range).
    pub lose_link: bool,
    /// Set: the link is lost and another client has it up again at once,
    /// before anyone can see it down.
    pub blip: bool,
    /// The same, once this many frames were sent.
    pub blip_after: Option<u64>,
    /// Set: a link comes up and falls at once, as when a tracker waking up
    /// is reached but not held. A pending `Connect` stays pending.
    pub flicker: bool,
    /// The link is lost once this many frames were sent.
    pub lose_link_after: Option<u64>,
    /// From this many frames sent on, the pose period is this one.
    pub slow_after: Option<(u64, Duration)>,
    /// From this many frames sent on, reading the device's properties (as
    /// asking whether it is connected does) takes this long.
    pub slow_reads_after: Option<(u64, Duration)>,
    pub frames_sent: u64,
    pub streaming: bool,
    notifying: HashSet<String>,
    /// The end of the resolution was signalled on this link.
    announced: bool,
    pending: Option<Pending>,
    last_frame: Option<Instant>,
    /// A command to apply: when, and whether it starts the stream.
    command: Option<(Instant, bool)>,
}

impl Device {
    /// Whether some services show.
    fn listed(&self) -> bool {
        self.services_after.is_none_or(|at| Instant::now() >= at)
    }

    /// Whether all do.
    fn resolved(&self) -> bool {
        let all = self
            .battery_service_after
            .is_none_or(|at| Instant::now() >= at);
        self.listed() && all && !self.unresolved
    }

    /// Whether the service at this node shows.
    fn shows(&self, service: &str) -> bool {
        self.listed() && (service != "service0020" || self.resolved())
    }

    fn drop_link(&mut self) {
        self.connected = false;
        self.announced = false;
        self.streaming = false;
        self.notifying.clear();
    }
}

/// A connection being made: its answers, and when it succeeds.
struct Pending {
    done: Message,
    cancelled: Message,
    due: Option<Instant>,
}

#[derive(Default)]
struct Adapter {
    /// Discovering clients, since when.
    discovering: HashMap<String, Instant>,
    devices: BTreeMap<String, Device>,
}

#[derive(Default)]
struct State {
    adapters: BTreeMap<String, Adapter>,
    log: Vec<String>,
    /// Replies not sent yet.
    delayed: Vec<(Instant, Message)>,
    stop: bool,
}

/// The simulation: dropped with its bus.
pub struct Sim {
    state: Arc<Mutex<State>>,
    thread: Option<std::thread::JoinHandle<()>>,
    daemon: Child,
    dir: std::path::PathBuf,
    pub bus: String,
}

impl Sim {
    /// A bus with these adapters and no device.
    pub fn new(adapters: &[&str]) -> Self {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "bz{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("bus.conf");
        // An abstract socket: nothing is left behind in /tmp.
        let socket = format!("omniphony-{}", dir.file_name().unwrap().to_string_lossy());
        std::fs::write(
            &config,
            format!(
                "<busconfig><type>system</type><listen>unix:abstract={socket}</listen>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/><allow user=\"*\"/></policy></busconfig>"
            ),
        )
        .unwrap();
        let mut daemon = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--nopidfile", "--print-address"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("these tests need dbus-daemon (package dbus)");
        let mut bus = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(daemon.stdout.take().unwrap()),
            &mut bus,
        )
        .unwrap();
        let bus = bus.trim().to_string();
        let state = Arc::new(Mutex::new(State::default()));
        for a in adapters {
            state
                .lock()
                .unwrap()
                .adapters
                .insert(a.to_string(), Adapter::default());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = {
            let (state, bus) = (Arc::clone(&state), bus.clone());
            std::thread::spawn(move || {
                let mut channel = Channel::open_private(&bus).unwrap();
                channel.register().unwrap();
                let conn = Connection::from(channel);
                conn.request_name("org.bluez", false, true, true).unwrap();
                conn.add_match_no_cb("type='signal',member='NameOwnerChanged'")
                    .unwrap();
                tx.send(()).unwrap();
                serve(&conn, &state);
            })
        };
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        Self {
            state,
            thread: Some(thread),
            daemon,
            dir,
            bus,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add_adapter(&self, adapter: &str) {
        self.lock()
            .adapters
            .insert(adapter.into(), Adapter::default());
    }

    pub fn remove_adapter(&self, adapter: &str) {
        self.lock().adapters.remove(adapter);
    }

    /// An awake Nx tracker on `adapter`, as `edit` changes it. Returns its
    /// address.
    pub fn device(&self, adapter: &str, n: u8, edit: impl FnOnce(&mut Device)) -> String {
        let address = format!("AA:BB:CC:DD:EE:{n:02X}");
        let mut device = Device {
            address: address.clone(),
            name: "Nx Tracker".into(),
            awake: true,
            battery: 83,
            ..Default::default()
        };
        edit(&mut device);
        let node = format!("dev_{}", address.replace(':', "_"));
        let mut state = self.lock();
        let adapter = state.adapters.get_mut(adapter).unwrap();
        adapter.devices.insert(node, device);
        address
    }

    /// Change device `n` of `adapter`.
    pub fn edit<T>(&self, adapter: &str, n: u8, edit: impl FnOnce(&mut Device) -> T) -> T {
        let node = format!("dev_AA_BB_CC_DD_EE_{n:02X}");
        let mut state = self.lock();
        let adapter = state.adapters.get_mut(adapter).unwrap();
        edit(adapter.devices.get_mut(&node).unwrap())
    }

    pub fn connected(&self, adapter: &str, n: u8) -> bool {
        self.edit(adapter, n, |d| d.connected)
    }

    pub fn connecting(&self, adapter: &str, n: u8) -> bool {
        self.edit(adapter, n, |d| d.pending.is_some())
    }

    /// How many calls of `what` were made (`Connect hci0/01`, ...).
    pub fn calls(&self, what: &str) -> usize {
        self.lock().log.iter().filter(|l| *l == what).count()
    }

    pub fn log(&self) -> String {
        self.lock().log.join("\n")
    }
}

impl Drop for Sim {
    fn drop(&mut self) {
        self.lock().stop = true;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn serve(conn: &Connection, state: &Mutex<State>) {
    loop {
        if conn
            .channel()
            .read_write(Some(Duration::from_millis(5)))
            .is_err()
        {
            return;
        }
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stop {
            return;
        }
        while let Some(msg) = conn.channel().pop_message() {
            match msg.msg_type() {
                dbus::MessageType::MethodCall => {
                    if let Some(reply) = handle(conn, &mut state, &msg) {
                        let _ = conn.send(reply);
                    }
                }
                dbus::MessageType::Signal => client_left(&mut state, &msg),
                _ => {}
            }
        }
        tick(conn, &mut state);
    }
}

/// A client is gone: so are its discovery and notifications.
fn client_left(state: &mut State, msg: &Message) {
    let (Some(name), _, Some(new)) = msg.get3::<String, String, String>() else {
        return;
    };
    if !new.is_empty() {
        return;
    }
    for adapter in state.adapters.values_mut() {
        adapter.discovering.remove(&name);
        for device in adapter.devices.values_mut() {
            device.notifying.remove(&name);
        }
    }
}

fn tick(conn: &Connection, state: &mut State) {
    let now = Instant::now();
    for (_, reply) in state.delayed.extract_if(.., |(due, _)| now >= *due) {
        let _ = conn.send(reply);
    }
    for (a, adapter) in &mut state.adapters {
        for (node, device) in &mut adapter.devices {
            let path = format!("/org/bluez/{a}/{node}");
            if let Some(pending) = &mut device.pending
                && device.awake
            {
                let due = *pending.due.get_or_insert(now + CONNECT_TIME);
                if now >= due {
                    let pending = device.pending.take().unwrap();
                    device.connected = true;
                    let mut changed = PropMap::new();
                    put(&mut changed, "Connected", true);
                    emit(conn, &path, "org.bluez.Device1", changed);
                    let _ = conn.send(pending.done);
                }
            }
            if device.connected && !device.announced && device.resolved() {
                device.announced = true;
                let mut changed = PropMap::new();
                put(&mut changed, "ServicesResolved", true);
                emit(conn, &path, "org.bluez.Device1", changed);
            }
            if std::mem::take(&mut device.flicker) && !device.connected {
                let mut changed = PropMap::new();
                put(&mut changed, "Connected", true);
                emit(conn, &path, "org.bluez.Device1", changed);
                emit_dropped(conn, &path);
            }
            if std::mem::take(&mut device.lose_link) && device.connected {
                device.drop_link();
                emit_dropped(conn, &path);
            }
            if device.blip_after.is_some_and(|n| device.frames_sent >= n) {
                device.blip_after = None;
                device.blip = true;
            }
            if std::mem::take(&mut device.blip) && device.connected {
                device.drop_link();
                emit_dropped(conn, &path);
                device.connected = true;
                let mut changed = PropMap::new();
                put(&mut changed, "Connected", true);
                emit(conn, &path, "org.bluez.Device1", changed);
            }
            if let Some((_, start)) = device.command.take_if(|(due, _)| now >= *due) {
                device.streaming = start && device.connected;
            }
            if device
                .lose_link_after
                .is_some_and(|n| device.frames_sent >= n)
            {
                device.lose_link_after = None;
                device.lose_link = true;
            }
            let period = match device.slow_after {
                Some((n, slow)) if device.frames_sent >= n => slow,
                _ => FRAME,
            };
            let streams = device.connected && device.streaming && !device.notifying.is_empty();
            if streams && device.last_frame.is_none_or(|t| now >= t + period) {
                device.last_frame = Some(now);
                device.frames_sent += 1;
                // Q1.14 identity (w = 0x4000): x, y, z, w or w first, both
                // are unit quaternions.
                let mut changed = PropMap::new();
                put(&mut changed, "Value", vec![0x00_u8, 0x40, 0, 0, 0, 0, 0, 0]);
                let path = format!("{path}/service0010/char0015");
                emit(conn, &path, "org.bluez.GattCharacteristic1", changed);
            }
        }
    }
    conn.channel().flush();
}

fn put<T: RefArg + 'static>(map: &mut PropMap, key: &str, value: T) {
    map.insert(key.into(), Variant(Box::new(value)));
}

fn emit(conn: &Connection, path: &str, interface: &str, changed: PropMap) {
    let signal = Message::new_signal(path, "org.freedesktop.DBus.Properties", "PropertiesChanged")
        .unwrap()
        .append3(interface, changed, Vec::<String>::new());
    let _ = conn.send(signal);
}

fn emit_dropped(conn: &Connection, path: &str) {
    let mut changed = PropMap::new();
    put(&mut changed, "Connected", false);
    put(&mut changed, "ServicesResolved", false);
    emit(conn, path, "org.bluez.Device1", changed);
}

fn error(msg: &Message, (name, text): Refusal) -> Option<Message> {
    let text = std::ffi::CString::new(text).unwrap();
    Some(msg.error(&name.into(), &text))
}

const UNKNOWN: Refusal = (
    "org.freedesktop.DBus.Error.UnknownObject",
    "Method doesn't exist",
);
const IN_PROGRESS: Refusal = (
    "org.bluez.Error.InProgress",
    "Operation already in progress",
);
const ALREADY_CONNECTED: Refusal = ("org.bluez.Error.AlreadyConnected", "Already Connected");
const FAILED: Refusal = ("org.bluez.Error.Failed", "Operation failed");
const NOT_CONNECTED: Refusal = ("org.bluez.Error.NotConnected", "Not Connected");

fn adapter_props(name: &str, adapter: &Adapter) -> PropMap {
    let mut p = PropMap::new();
    put(
        &mut p,
        "Address",
        format!("00:00:00:00:00:{:0>2}", &name[3..]),
    );
    put(&mut p, "AddressType", "public".to_string());
    put(&mut p, "Name", name.to_string());
    put(&mut p, "Alias", name.to_string());
    put(&mut p, "Class", 0_u32);
    put(&mut p, "Powered", true);
    put(&mut p, "Discoverable", false);
    put(&mut p, "Pairable", true);
    put(&mut p, "DiscoverableTimeout", 0_u32);
    put(&mut p, "PairableTimeout", 0_u32);
    put(&mut p, "Discovering", !adapter.discovering.is_empty());
    put(&mut p, "UUIDs", Vec::<String>::new());
    put(&mut p, "Modalias", "usb:v1D6Bp0246d0540".to_string());
    p
}

fn device_props(adapter: &str, device: &Device, discovering: bool) -> PropMap {
    let mut p = PropMap::new();
    put(&mut p, "Address", device.address.clone());
    put(&mut p, "AddressType", "random".to_string());
    put(&mut p, "Name", device.name.clone());
    let alias = device.alias.clone().unwrap_or(device.name.clone());
    put(&mut p, "Alias", alias);
    put(&mut p, "Paired", false);
    put(&mut p, "Bonded", false);
    put(&mut p, "Trusted", false);
    put(&mut p, "Blocked", false);
    put(&mut p, "LegacyPairing", false);
    put(&mut p, "Connected", device.connected);
    put(
        &mut p,
        "ServicesResolved",
        device.connected && device.resolved(),
    );
    put(&mut p, "UUIDs", Vec::<String>::new());
    put(
        &mut p,
        "Adapter",
        dbus::Path::from(format!("/org/bluez/{adapter}")),
    );
    if discovering && device.awake && !device.connected {
        put(&mut p, "RSSI", -50_i16);
    }
    p
}

fn char_props(uuid: &str, flags: &[&str], service: &str) -> PropMap {
    let mut p = PropMap::new();
    put(&mut p, "UUID", uuid.to_string());
    let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
    put(&mut p, "Flags", flags);
    put(&mut p, "Service", dbus::Path::from(service.to_string()));
    put(&mut p, "MTU", 23_u16);
    p
}

/// Whether BlueZ knows the device yet.
fn listed(adapter: &Adapter, device: &Device) -> bool {
    device.found_after.is_none_or(|after| {
        adapter
            .discovering
            .values()
            .any(|since| since.elapsed() >= after)
    })
}

fn handle(conn: &Connection, state: &mut State, msg: &Message) -> Option<Message> {
    let path = msg.path()?.to_string();
    let interface = msg.interface().map(|i| i.to_string()).unwrap_or_default();
    let member = msg.member()?.to_string();
    let client = msg.sender()?.to_string();
    if member == "GetManagedObjects" {
        let mut objects: HashMap<dbus::Path, HashMap<String, PropMap>> = HashMap::new();
        for (a, adapter) in &state.adapters {
            let one = HashMap::from([("org.bluez.Adapter1".into(), adapter_props(a, adapter))]);
            objects.insert(format!("/org/bluez/{a}").into(), one);
            for (node, device) in &adapter.devices {
                if listed(adapter, device) {
                    let props = device_props(a, device, !adapter.discovering.is_empty());
                    let one = HashMap::from([("org.bluez.Device1".into(), props)]);
                    objects.insert(format!("/org/bluez/{a}/{node}").into(), one);
                }
            }
        }
        return Some(msg.method_return().append1(objects));
    }
    let mut parts = path.strip_prefix("/org/bluez/").unwrap_or("").split('/');
    let a = parts.next().unwrap_or("").to_string();
    let rest: Vec<&str> = parts.collect();
    let Some(adapter) = state.adapters.get_mut(&a) else {
        return error(msg, UNKNOWN);
    };
    let get = |props: PropMap| {
        if member == "GetAll" {
            return Some(msg.method_return().append1(props));
        }
        let (_, key): (String, String) = msg.read2().ok()?;
        match props.into_iter().find(|(k, _)| *k == key) {
            Some((_, value)) => Some(msg.method_return().append1(value)),
            None => error(
                msg,
                ("org.freedesktop.DBus.Error.InvalidArgs", "No such property"),
            ),
        }
    };
    let is_get = interface == "org.freedesktop.DBus.Properties" && member != "Set";
    if rest.is_empty() {
        if is_get {
            return get(adapter_props(&a, adapter));
        }
        return match member.as_str() {
            "StartDiscovery" if adapter.discovering.contains_key(&client) => {
                error(msg, IN_PROGRESS)
            }
            "StartDiscovery" => {
                adapter.discovering.insert(client, Instant::now());
                state.log.push(format!("StartDiscovery {a}"));
                Some(msg.method_return())
            }
            "StopDiscovery" if adapter.discovering.remove(&client).is_none() => error(msg, FAILED),
            _ => Some(msg.method_return()),
        };
    }
    let discovering = !adapter.discovering.is_empty();
    let Some(device) = adapter.devices.get_mut(rest[0]) else {
        return error(msg, UNKNOWN);
    };
    if device.ghost {
        return error(msg, UNKNOWN);
    }
    let id = format!("{a}/{}", &device.address[15..]);
    if member == "Introspect" {
        let mut nodes: Vec<&str> = match rest.len() {
            1 if device.connected => CHARS
                .iter()
                .map(|c| c.0)
                .filter(|service| device.shows(service))
                .collect(),
            2 => CHARS
                .iter()
                .filter(|c| c.0 == rest[1])
                .map(|c| c.2)
                .collect(),
            _ => Vec::new(),
        };
        nodes.dedup();
        let nodes: String = nodes
            .iter()
            .map(|n| format!("<node name=\"{n}\"/>"))
            .collect();
        return Some(msg.method_return().append1(format!("<node>{nodes}</node>")));
    }
    if rest.len() == 1 {
        if is_get {
            let reply = get(device_props(&a, device, discovering));
            return match device.slow_reads_after {
                Some((n, slow)) if device.frames_sent >= n => {
                    state.delayed.push((Instant::now() + slow, reply?));
                    None
                }
                _ => reply,
            };
        }
        match member.as_str() {
            "Connect" => {
                state.log.push(format!("Connect {id}"));
                if std::mem::take(&mut device.raced) {
                    device.connected = true;
                    return error(msg, ALREADY_CONNECTED);
                }
                if device.connected {
                    return Some(msg.method_return());
                }
                if device.pending.is_some() {
                    return error(msg, IN_PROGRESS);
                }
                if let Some(refusal) = device.refuse_connect {
                    return error(msg, refusal);
                }
                device.pending = Some(Pending {
                    done: msg.method_return(),
                    cancelled: error(msg, FAILED)?,
                    due: None,
                });
                return None;
            }
            "Disconnect" => {
                state.log.push(format!("Disconnect {id}"));
                if device.refuse_disconnect > 0 {
                    device.refuse_disconnect -= 1;
                    device.flicker |= device.flicker_on_refusal;
                    return error(msg, FAILED);
                }
                if device.ignore_disconnect > 0 {
                    device.ignore_disconnect -= 1;
                    return None;
                }
                if let Some(pending) = device.pending.take() {
                    let _ = conn.send(pending.cancelled);
                }
                device.drop_link();
                emit_dropped(conn, &path);
            }
            _ => {}
        }
        return Some(msg.method_return());
    }
    let service = format!("/org/bluez/{a}/{}/{}", rest[0], rest[1]);
    if rest.len() == 2 {
        let Some(c) = CHARS.iter().find(|c| c.0 == rest[1]) else {
            return error(msg, UNKNOWN);
        };
        let mut props = PropMap::new();
        put(&mut props, "UUID", c.1.to_string());
        put(&mut props, "Primary", true);
        return get(props);
    }
    let Some(c) = CHARS.iter().find(|c| c.0 == rest[1] && c.2 == rest[2]) else {
        return error(msg, UNKNOWN);
    };
    if is_get {
        return get(char_props(c.3, c.4, &service));
    }
    if !device.connected {
        return error(msg, NOT_CONNECTED);
    }
    match member.as_str() {
        "StartNotify" => {
            state.log.push(format!("StartNotify {id}"));
            if device.refuse_notify > 0 {
                if device.refuse_notify != u32::MAX {
                    device.refuse_notify -= 1;
                }
                return error(msg, NOT_AUTHORIZED);
            }
            device.notifying.insert(client);
            let due = Instant::now() + device.notify_delay;
            state.delayed.push((due, msg.method_return()));
            return None;
        }
        "StopNotify" => {
            state.log.push(format!("StopNotify {id}"));
            device.notifying.remove(&client);
        }
        "WriteValue" if std::mem::take(&mut device.drop_on_write) => {
            device.drop_link();
            let reply = error(msg, NOT_CONNECTED);
            emit_dropped(conn, &format!("/org/bluez/{a}/{}", rest[0]));
            return reply;
        }
        "WriteValue" => {
            let value: Vec<u8> = msg.get1().unwrap_or_default();
            let start = value.get(4) == Some(&1);
            if start || !device.ignore_stop {
                device.command = Some((Instant::now() + device.apply_delay, start));
            }
            let due = Instant::now() + device.ack_delay;
            state.delayed.push((due, msg.method_return()));
            return None;
        }
        "ReadValue" => {
            state.log.push(format!("ReadValue {id}"));
            let due = Instant::now() + device.battery_delay;
            let reply = msg.method_return().append1(vec![device.battery]);
            state.delayed.push((due, reply));
            return None;
        }
        _ => {}
    }
    Some(msg.method_return())
}
