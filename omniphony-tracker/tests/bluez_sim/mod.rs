//! A simulated BlueZ on a private D-Bus bus: adapters, devices and the Nx
//! GATT services, as far as the helper uses them. The helper under test is
//! the real binary; only its system bus address is redirected.
//!
//! What it models on purpose, because the helper depends on it:
//! - a device is listed from a cache whether or not it is awake; only one heard
//!   by a running discovery has an RSSI (unless it keeps an earlier one,
//!   `rssi_retained`); its RSSI is signalled when it is first heard since
//!   every discovery stopped, not at each advertisement (BlueZ only signals
//!   a change of several dB, and none for an RSSI kept from before);
//! - `Connect` stays pending until the device wakes; another request meanwhile
//!   gets `InProgress`; a pending one outlives its client's reply timeout;
//! - `Disconnect` is device-wide: it drops every client's link, and cancels a
//!   pending connection whoever asked for it;
//! - `Connect` to a device already up succeeds at once, whoever brought it up;
//! - discovery and notifications are per client, released when it leaves; a
//!   notification registration outlives the link when `retain_notify` is set;
//! - a powered-off adapter neither discovers nor keeps links, and is powered
//!   only by a client's write (logged).
//!
//! The bus admits only the account running the tests, and nobody eavesdrops.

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

/// The orientation every frame carries, `(x, y, z, w)`: four distinct
/// components, so that an axis swap or a sign shows.
pub const POSE: [f32; 4] = [0.6, -0.48, 0.36, 0.529_150_3];

/// [`POSE`] on the wire, as the tracker sends it: four little-endian
/// Q1.14 `i16` in `(x, y, z, w)` order, then its constant `00 03` trailer.
const POSE_FRAME: [u8; 10] = {
    const fn q14(v: i16) -> [u8; 2] {
        v.to_le_bytes()
    }
    let (x, y, z, w) = (q14(9830), q14(-7864), q14(5898), q14(8670));
    [x[0], x[1], y[0], y[1], z[0], z[1], w[0], w[1], 0x00, 0x03]
};
/// The client name another discovering client is known by.
pub const OTHER_CLIENT: &str = ":other";

pub type Refusal = (&'static str, &'static str);
// For the diagnostics' scenarios.
#[allow(dead_code)]
pub const AUTH_REJECTED: Refusal = (
    "org.bluez.Error.AuthenticationRejected",
    "Authentication Rejected",
);
pub const ABORTED: Refusal = ("org.bluez.Error.Failed", "le-connection-abort-by-local");
pub const NOT_AUTHORIZED: Refusal = ("org.bluez.Error.NotAuthorized", "Not Authorized");
pub const NOT_PERMITTED: Refusal = ("org.bluez.Error.NotPermitted", "Notify acquired");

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
    /// The same, and BlueZ answers that `Connect` with a success, as it does
    /// for a device whose LE link is up.
    pub raced_up: bool,
    /// Its RSSI stays listed while asleep, from an advertisement heard
    /// before (BlueZ keeps it while another client's discovery runs).
    pub rssi_retained: bool,
    /// Every answer to a call on its object comes this late (in order).
    pub slow_replies: Duration,
    /// Reads of its properties are answered this late.
    pub props_delay: Duration,
    /// Reads of its properties are answered this late only when device
    /// `.0` of its adapter was read under its new name ([`renamed_after`])
    /// since the last listing: a slow device a look reaches after the
    /// renamed one (BlueZ lists in a hash's order, different every time).
    ///
    /// [`renamed_after`]: Device::renamed_after
    pub slow_behind: Option<(u8, Duration)>,
    /// Read under this name once a discovery on its adapter has run this
    /// long: renamed after the first look of every window.
    pub renamed_after: Option<(Duration, String)>,
    /// Fail this many reads of its properties.
    pub fail_props: u32,
    /// Notification registrations outlive the link, and come back with it.
    pub retain_notify: bool,
    /// Refuse this many start / stop commands.
    pub refuse_write: u32,
    /// Its link comes up without `Connected` being signalled (BlueZ 5.66 to
    /// 5.72, when ATT completes before the kernel's connected event).
    pub quiet_connect: bool,
    /// The next `Connect` to complete is answered, then its link (quiet or
    /// not) is signalled down and another client's signalled up, before any
    /// read of `Connected` is answered.
    pub handed_over_on_connect: bool,
    /// The links of this many `Connect` calls to complete fall at once,
    /// after the answer (reached, then lost).
    pub drop_on_connect: u32,
    /// A `Connect` while another is pending is answered `Failed` with
    /// `EALREADY`'s message, as BlueZ 5.66 to 5.72 do for an LE link.
    pub busy_as_failed: bool,
    /// Register this many `StartNotify` calls, answering them with a timeout.
    pub notify_ambiguous: u32,
    /// Its RSSI was signalled since the last discovery stopped.
    rssi_signalled: bool,
    /// Refuse this many `StartNotify` calls (`u32::MAX`: all).
    pub refuse_notify: u32,
    /// Another client holds its notifications through `AcquireNotify`:
    /// `StartNotify` is refused, and any `StopNotify` closes that client's
    /// socket first, whoever sends it (BlueZ 5.66 to 5.88).
    pub acquired: bool,
    /// The answer to this many `StopNotify` calls that released is lost.
    pub lose_stop_reply: u32,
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
    pub frames_sent: u64,
    /// Sends this many frames, then falls silent.
    pub frames_limit: Option<u64>,
    /// Once silent after `frames_limit`, sends one notification that is not
    /// an orientation (ten zero bytes) this long after its last frame.
    pub undecodable_after: Option<Duration>,
    /// Its characteristic objects are listed (`GetManagedObjects`) only
    /// this long after its first registration: BlueZ still exporting them.
    pub chars_listed_late: Duration,
    first_notify: Option<Instant>,
    /// From its first registration, BlueZ's object listings are held this
    /// long (BlueZ busy: answered in order, all at the end).
    pub objects_stall: Duration,
    objects_stalled_until: Option<Instant>,
    pub streaming: bool,
    notifying: HashSet<String>,
    /// The end of the resolution was signalled on this link.
    announced: bool,
    pending: Option<Pending>,
    last_frame: Option<Instant>,
    /// A command to apply: when, and whether it starts the stream.
    command: Option<(Instant, bool)>,
    /// The frame period the last start command asked for (its rate).
    asked_period: Option<Duration>,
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
        if !self.retain_notify {
            self.notifying.clear();
        }
    }
}

/// A connection being made: its answers (none for another client's), and
/// when it succeeds.
struct Pending {
    done: Option<Message>,
    cancelled: Option<Message>,
    due: Option<Instant>,
}

#[derive(Default)]
struct Adapter {
    /// Discovering clients, since when.
    discovering: HashMap<String, Instant>,
    devices: BTreeMap<String, Device>,
    /// Refuse this many `StopDiscovery` calls, the discovery going on.
    refuse_stop: u32,
    /// Answer this many `StartDiscovery` calls with a timeout, the discovery
    /// started all the same.
    ambiguous_start: u32,
    /// Answer this many `StartDiscovery` calls "in progress", starting
    /// nothing.
    start_in_progress: u32,
    /// Powered off.
    off: bool,
    /// `StopDiscovery` is answered this late.
    slow_stop: Duration,
}

#[derive(Default)]
struct State {
    adapters: BTreeMap<String, Adapter>,
    log: Vec<String>,
    /// Replies not sent yet.
    delayed: Vec<(Instant, Message)>,
    /// Objects removed, whose removal is not signalled yet.
    removed: Vec<String>,
    /// The devices whose properties were read under a new name since the
    /// last listing.
    renamed_reads: Vec<String>,
    /// BlueZ is to leave the bus for this long ([`Sim::restart_bluez`]).
    restart: Option<Duration>,
    stop: bool,
}

/// The simulation: dropped with its bus.
pub struct Sim {
    state: Arc<Mutex<State>>,
    thread: Option<std::thread::JoinHandle<()>>,
    daemon: Child,
    dir: std::path::PathBuf,
    pub bus: String,
    /// The bus's configuration.
    pub policy: String,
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
        // No user rule: the bus admits only the account it runs as. Nobody
        // eavesdrops.
        let policy = format!(
            "<busconfig><type>system</type><listen>unix:abstract={socket}</listen>\
             <policy context=\"default\"><allow send_destination=\"*\"/>\
             <allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>"
        );
        std::fs::write(&config, &policy).unwrap();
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
                let mut ready = Some(tx);
                // A restart leaves the bus and comes back as another client,
                // under a new unique name, as a restarted daemon does.
                loop {
                    let mut channel = Channel::open_private(&bus).unwrap();
                    channel.register().unwrap();
                    let conn = Connection::from(channel);
                    conn.request_name("org.bluez", false, true, true).unwrap();
                    conn.add_match_no_cb("type='signal',member='NameOwnerChanged'")
                        .unwrap();
                    if let Some(tx) = ready.take() {
                        tx.send(()).unwrap();
                    }
                    match serve(&conn, &state) {
                        Some(down) => {
                            drop(conn);
                            std::thread::sleep(down);
                        }
                        None => return,
                    }
                }
            })
        };
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        Self {
            state,
            thread: Some(thread),
            daemon,
            dir,
            bus,
            policy,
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

    /// Device `n` is removed (`bluetoothctl remove`): its object goes, with
    /// its link, and its removal is signalled.
    pub fn remove_device(&self, adapter: &str, n: u8) {
        let node = format!("dev_AA_BB_CC_DD_EE_{n:02X}");
        let mut state = self.lock();
        state
            .adapters
            .get_mut(adapter)
            .unwrap()
            .devices
            .remove(&node);
        state.removed.push(format!("/org/bluez/{adapter}/{node}"));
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

    /// Another client asks for device `n`'s link.
    pub fn connect_for_another(&self, adapter: &str, n: u8) {
        self.edit(adapter, n, |d| {
            d.pending = Some(Pending {
                done: None,
                cancelled: None,
                due: None,
            })
        })
    }

    /// How many clients are registered for device `n`'s notifications.
    pub fn notifying(&self, adapter: &str, n: u8) -> usize {
        self.edit(adapter, n, |d| d.notifying.len())
    }

    /// Another client runs a discovery on `adapter` from now on.
    pub fn discover_for_another(&self, adapter: &str) {
        let mut state = self.lock();
        let adapter = state.adapters.get_mut(adapter).unwrap();
        adapter
            .discovering
            .insert(OTHER_CLIENT.into(), Instant::now());
    }

    /// Refuse the next `stops` `StopDiscovery` calls on `adapter`, and answer
    /// the next `starts` `StartDiscovery` calls with a timeout.
    pub fn trouble_discovery(&self, adapter: &str, stops: u32, starts: u32) {
        let mut state = self.lock();
        let adapter = state.adapters.get_mut(adapter).unwrap();
        adapter.refuse_stop = stops;
        adapter.ambiguous_start = starts;
    }

    /// Answer the next `starts` `StartDiscovery` calls on `adapter` "in
    /// progress", though no discovery of the caller's runs.
    pub fn discovery_in_progress(&self, adapter: &str, starts: u32) {
        let mut state = self.lock();
        let adapter = state.adapters.get_mut(adapter).unwrap();
        adapter.start_in_progress = starts;
    }

    /// Power `adapter` on or off, as the user does: off, its links drop and
    /// its discoveries end.
    pub fn power(&self, adapter: &str, on: bool) {
        let mut state = self.lock();
        let a = state.adapters.get_mut(adapter).unwrap();
        a.off = !on;
        if !on {
            a.discovering.clear();
            for device in a.devices.values_mut() {
                device.pending = None;
                device.lose_link |= device.connected;
            }
        }
    }

    /// How many clients but [`OTHER_CLIENT`] discover on `adapter`.
    pub fn discovering(&self, adapter: &str) -> usize {
        let state = self.lock();
        let a = &state.adapters[adapter];
        a.discovering.keys().filter(|c| *c != OTHER_CLIENT).count()
    }

    /// BlueZ leaves the bus for `down`, then comes back: every link,
    /// pending connection, discovery and registration is lost with it.
    pub fn restart_bluez(&self, down: Duration) {
        self.lock().restart = Some(down);
    }

    /// `StopDiscovery` on `adapter` is answered `delay` late.
    pub fn slow_stop(&self, adapter: &str, delay: Duration) {
        self.lock().adapters.get_mut(adapter).unwrap().slow_stop = delay;
    }

    /// From another client, sent straight to every other client: device
    /// `n`'s properties `changed` on `interface`, at `node` under it (`""`
    /// for the device itself). None of it is true.
    pub fn forge_properties(
        &self,
        adapter: &str,
        n: u8,
        node: &str,
        interface: &str,
        changed: PropMap,
    ) {
        let mut channel = Channel::open_private(&self.bus).unwrap();
        channel.register().unwrap();
        let conn = Connection::from(channel);
        let proxy = conn.with_proxy(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            Duration::from_secs(2),
        );
        let (names,): (Vec<String>,) = proxy
            .method_call("org.freedesktop.DBus", "ListNames", ())
            .unwrap();
        let (owner,): (String,) = proxy
            .method_call("org.freedesktop.DBus", "GetNameOwner", ("org.bluez",))
            .unwrap();
        let me = conn.unique_name().to_string();
        let path = format!("/org/bluez/{adapter}/dev_AA_BB_CC_DD_EE_{n:02X}{node}");
        for name in names
            .iter()
            .filter(|n| n.starts_with(':') && **n != owner && **n != me)
        {
            let mut changed_copy = PropMap::new();
            for (k, v) in &changed {
                changed_copy.insert(k.clone(), Variant(v.0.box_clone()));
            }
            let mut signal = Message::new_signal(
                &*path,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
            )
            .unwrap()
            .append3(interface, changed_copy, Vec::<String>::new());
            signal.set_destination(Some(name.clone().into()));
            conn.send(signal).unwrap();
        }
        conn.channel().flush();
    }

    /// From another client: signals sent straight to every other client,
    /// saying that device `n` of `adapter` lost its link and was removed,
    /// and that BlueZ left the bus. None of it is true.
    pub fn forge_signals(&self, adapter: &str, n: u8) {
        let mut channel = Channel::open_private(&self.bus).unwrap();
        channel.register().unwrap();
        let conn = Connection::from(channel);
        let proxy = conn.with_proxy(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            Duration::from_secs(2),
        );
        let (names,): (Vec<String>,) = proxy
            .method_call("org.freedesktop.DBus", "ListNames", ())
            .unwrap();
        let (owner,): (String,) = proxy
            .method_call("org.freedesktop.DBus", "GetNameOwner", ("org.bluez",))
            .unwrap();
        let me = conn.unique_name().to_string();
        let path = format!("/org/bluez/{adapter}/dev_AA_BB_CC_DD_EE_{n:02X}");
        for name in names
            .iter()
            .filter(|n| n.starts_with(':') && **n != owner && **n != me)
        {
            let mut changed = PropMap::new();
            put(&mut changed, "Connected", false);
            let signals = [
                Message::new_signal(
                    &*path,
                    "org.freedesktop.DBus.Properties",
                    "PropertiesChanged",
                )
                .unwrap()
                .append3("org.bluez.Device1", changed, Vec::<String>::new()),
                Message::new_signal(
                    "/",
                    "org.freedesktop.DBus.ObjectManager",
                    "InterfacesRemoved",
                )
                .unwrap()
                .append2(
                    dbus::Path::from(path.clone()),
                    vec!["org.bluez.Device1".to_string()],
                ),
                Message::new_signal(
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "NameOwnerChanged",
                )
                .unwrap()
                .append3("org.bluez", owner.clone(), String::new()),
            ];
            for mut signal in signals {
                signal.set_destination(Some(name.clone().into()));
                conn.send(signal).unwrap();
            }
        }
        conn.channel().flush();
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

/// Until the simulation ends (`None`) or BlueZ is to leave the bus for a
/// while (`Some`).
fn serve(conn: &Connection, state: &Mutex<State>) -> Option<Duration> {
    loop {
        if conn
            .channel()
            .read_write(Some(Duration::from_millis(5)))
            .is_err()
        {
            return None;
        }
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stop {
            return None;
        }
        if let Some(down) = state.restart.take() {
            state.delayed.clear();
            for adapter in state.adapters.values_mut() {
                adapter.discovering.clear();
                for device in adapter.devices.values_mut() {
                    device.pending = None;
                    device.drop_link();
                    device.notifying.clear();
                }
            }
            return Some(down);
        }
        while let Some(msg) = conn.channel().pop_message() {
            match msg.msg_type() {
                dbus::MessageType::MethodCall => {
                    if let Some(reply) = handle(conn, &mut state, &msg) {
                        match reply_delay(&state, &msg) {
                            Duration::ZERO => {
                                let _ = conn.send(reply);
                            }
                            delay => state.delayed.push((Instant::now() + delay, reply)),
                        }
                    }
                }
                dbus::MessageType::Signal => client_left(&mut state, &msg),
                _ => {}
            }
        }
        tick(conn, &mut state);
    }
}

/// How late the answer to `msg` comes: a call on a device's own object.
fn reply_delay(state: &State, msg: &Message) -> Duration {
    let Some(path) = msg.path() else {
        return Duration::ZERO;
    };
    let mut parts = path.strip_prefix("/org/bluez/").unwrap_or("").split('/');
    let (Some(a), Some(node), None) = (parts.next(), parts.next(), parts.next()) else {
        return Duration::ZERO;
    };
    let Some(device) = state.adapters.get(a).and_then(|a| a.devices.get(node)) else {
        return Duration::ZERO;
    };
    let read = msg.interface().as_deref() == Some("org.freedesktop.DBus.Properties");
    let behind = device.slow_behind.as_ref().filter(|(n, _)| {
        let ahead = format!("{a}/{n:02X}");
        state.renamed_reads.contains(&ahead)
    });
    let props = match (read, behind) {
        (false, _) => Duration::ZERO,
        (true, Some((_, delay))) => device.props_delay.max(*delay),
        (true, None) => device.props_delay,
    };
    device.slow_replies.max(props)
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
    for path in state.removed.drain(..) {
        let signal = Message::new_signal(
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "InterfacesRemoved",
        )
        .unwrap()
        .append2(
            dbus::Path::from(path),
            vec!["org.bluez.Device1".to_string()],
        );
        let _ = conn.send(signal);
    }
    for (a, adapter) in &mut state.adapters {
        // An awake device is signalled when a discovery first hears it,
        // since every discovery stopped (its RSSI then went from none to
        // some); a steady one is not signalled again.
        if adapter.discovering.is_empty() {
            for device in adapter.devices.values_mut() {
                device.rssi_signalled = false;
            }
        } else {
            let heard: Vec<String> = adapter
                .devices
                .iter()
                .filter(|(_, d)| {
                    d.awake
                        && !d.connected
                        && !d.ghost
                        && !d.rssi_signalled
                        && !d.rssi_retained
                        && listed(adapter, d)
                })
                .map(|(node, _)| node.clone())
                .collect();
            for node in heard {
                adapter.devices.get_mut(&node).unwrap().rssi_signalled = true;
                let mut changed = PropMap::new();
                put(&mut changed, "RSSI", -50_i16);
                let path = format!("/org/bluez/{a}/{node}");
                emit(conn, &path, "org.bluez.Device1", changed);
            }
        }
        for (node, device) in &mut adapter.devices {
            let path = format!("/org/bluez/{a}/{node}");
            if let Some(pending) = &mut device.pending
                && device.awake
            {
                let due = *pending.due.get_or_insert(now + CONNECT_TIME);
                if now >= due {
                    let pending = device.pending.take().unwrap();
                    device.connected = true;
                    if !device.quiet_connect {
                        let mut changed = PropMap::new();
                        put(&mut changed, "Connected", true);
                        emit(conn, &path, "org.bluez.Device1", changed);
                    }
                    if let Some(done) = pending.done {
                        let _ = conn.send(done);
                    }
                    if std::mem::take(&mut device.handed_over_on_connect) {
                        emit_dropped(conn, &path);
                        let mut changed = PropMap::new();
                        put(&mut changed, "Connected", true);
                        emit(conn, &path, "org.bluez.Device1", changed);
                    } else if device.drop_on_connect > 0 {
                        device.drop_on_connect -= 1;
                        device.drop_link();
                        emit_dropped(conn, &path);
                    }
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
                _ => device.asked_period.unwrap_or(FRAME),
            };
            let streams = device.connected
                && device.streaming
                && !device.notifying.is_empty()
                && device.frames_limit.is_none_or(|n| device.frames_sent < n);
            if streams && device.last_frame.is_none_or(|t| now >= t + period) {
                device.last_frame = Some(now);
                device.frames_sent += 1;
                let mut changed = PropMap::new();
                put(&mut changed, "Value", POSE_FRAME.to_vec());
                let path = format!("{path}/service0010/char0015");
                emit(conn, &path, "org.bluez.GattCharacteristic1", changed);
            } else if device.connected
                && device.streaming
                && device.frames_limit.is_some_and(|n| device.frames_sent >= n)
                && let Some(last) = device.last_frame
                && device
                    .undecodable_after
                    .is_some_and(|after| now >= last + after)
            {
                device.undecodable_after = None;
                let mut changed = PropMap::new();
                put(&mut changed, "Value", vec![0_u8; 10]);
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
const NO_REPLY: Refusal = (
    "org.freedesktop.DBus.Error.NoReply",
    "Did not receive a reply",
);
const NO_NOTIFY: Refusal = ("org.bluez.Error.Failed", "No notify session started");
const ALREADY_FAILED: Refusal = ("org.bluez.Error.Failed", "Operation already in progress");
const NOT_READY: Refusal = ("org.bluez.Error.NotReady", "Resource Not Ready");
const NO_DISCOVERY: Refusal = ("org.bluez.Error.Failed", "No discovery started");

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
    put(&mut p, "Powered", !adapter.off);
    put(&mut p, "Discoverable", false);
    put(&mut p, "Pairable", true);
    put(&mut p, "DiscoverableTimeout", 0_u32);
    put(&mut p, "PairableTimeout", 0_u32);
    put(&mut p, "Discovering", !adapter.discovering.is_empty());
    put(&mut p, "UUIDs", Vec::<String>::new());
    put(&mut p, "Modalias", "usb:v1D6Bp0246d0540".to_string());
    p
}

/// `discovering`: since how long the adapter's longest discovery runs.
fn device_props(adapter: &str, device: &Device, discovering: Option<Duration>) -> PropMap {
    let mut p = PropMap::new();
    put(&mut p, "Address", device.address.clone());
    put(&mut p, "AddressType", "random".to_string());
    let renamed = renamed(device, discovering);
    let name = renamed.unwrap_or(&device.name).clone();
    put(&mut p, "Name", name.clone());
    let alias = match renamed {
        Some(_) => name,
        None => device.alias.clone().unwrap_or(name),
    };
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
    if discovering.is_some() && (device.awake || device.rssi_retained) && !device.connected {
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

/// The name the device is read under, if [`Device::renamed_after`] applies.
fn renamed(device: &Device, discovering: Option<Duration>) -> Option<&String> {
    device
        .renamed_after
        .as_ref()
        .filter(|(after, _)| discovering.is_some_and(|d| d >= *after))
        .map(|(_, name)| name)
}

/// Since how long the adapter's longest discovery runs.
fn discovering_for(adapter: &Adapter) -> Option<Duration> {
    adapter
        .discovering
        .values()
        .map(|since| since.elapsed())
        .max()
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
        state.log.push("GetManagedObjects".into());
        state.renamed_reads.clear();
        let mut objects: HashMap<dbus::Path, HashMap<String, PropMap>> = HashMap::new();
        for (a, adapter) in &state.adapters {
            let one = HashMap::from([("org.bluez.Adapter1".into(), adapter_props(a, adapter))]);
            objects.insert(format!("/org/bluez/{a}").into(), one);
            for (node, device) in &adapter.devices {
                if listed(adapter, device) {
                    let props = device_props(a, device, discovering_for(adapter));
                    let one = HashMap::from([("org.bluez.Device1".into(), props)]);
                    objects.insert(format!("/org/bluez/{a}/{node}").into(), one);
                }
                // Its GATT objects, as far as resolved, while it is up.
                if !device.connected || device.ghost {
                    continue;
                }
                let chars_listed = device
                    .first_notify
                    .is_none_or(|t| t.elapsed() >= device.chars_listed_late);
                for (service, service_uuid, characteristic, uuid, flags) in CHARS {
                    if !device.shows(service) {
                        continue;
                    }
                    let at = format!("/org/bluez/{a}/{node}/{service}");
                    let mut props = PropMap::new();
                    put(&mut props, "UUID", service_uuid.to_string());
                    put(&mut props, "Primary", true);
                    let one = HashMap::from([("org.bluez.GattService1".into(), props)]);
                    objects.insert(at.clone().into(), one);
                    if !chars_listed {
                        continue;
                    }
                    let props = char_props(uuid, flags, &at);
                    let one = HashMap::from([("org.bluez.GattCharacteristic1".into(), props)]);
                    objects.insert(format!("{at}/{characteristic}").into(), one);
                }
            }
        }
        let reply = msg.method_return().append1(objects);
        let now = Instant::now();
        let stalled = state
            .adapters
            .values_mut()
            .flat_map(|a| a.devices.values_mut())
            .find_map(|d| {
                let since = d.first_notify.filter(|_| !d.objects_stall.is_zero())?;
                let until = *d
                    .objects_stalled_until
                    .get_or_insert(since + d.objects_stall);
                (now < until).then_some(until)
            });
        if let Some(due) = stalled {
            state.log.push("GetManagedObjects stalled".into());
            state.delayed.push((due, reply));
            return None;
        }
        return Some(reply);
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
            "Set" => {
                let (_, key, value): (String, String, Variant<Box<dyn RefArg>>) =
                    msg.read3().ok()?;
                state.log.push(format!("Set {a} {key}"));
                if key == "Powered"
                    && let Some(on) = value.0.as_u64()
                {
                    adapter.off = on == 0;
                }
                Some(msg.method_return())
            }
            "StartDiscovery" | "StopDiscovery" if adapter.off => error(msg, NOT_READY),
            "StartDiscovery" if adapter.start_in_progress > 0 => {
                adapter.start_in_progress -= 1;
                state.log.push(format!("StartDiscovery {a} in progress"));
                error(msg, IN_PROGRESS)
            }
            "StartDiscovery" if adapter.discovering.contains_key(&client) => {
                state.log.push(format!("StartDiscovery {a} busy"));
                error(msg, IN_PROGRESS)
            }
            "StartDiscovery" => {
                adapter.discovering.insert(client, Instant::now());
                state.log.push(format!("StartDiscovery {a}"));
                if adapter.ambiguous_start > 0 {
                    adapter.ambiguous_start -= 1;
                    return error(msg, NO_REPLY);
                }
                Some(msg.method_return())
            }
            "StopDiscovery" if adapter.refuse_stop > 0 => {
                adapter.refuse_stop -= 1;
                state.log.push(format!("StopDiscovery {a} refused"));
                error(msg, FAILED)
            }
            "StopDiscovery" if adapter.discovering.remove(&client).is_none() => {
                error(msg, NO_DISCOVERY)
            }
            "StopDiscovery" if !adapter.slow_stop.is_zero() => {
                state.log.push(format!("StopDiscovery {a} slow"));
                let due = Instant::now() + adapter.slow_stop;
                state.delayed.push((due, msg.method_return()));
                None
            }
            _ => Some(msg.method_return()),
        };
    }
    let discovering = discovering_for(adapter);
    let off = adapter.off;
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
        if is_get && device.fail_props > 0 {
            device.fail_props -= 1;
            return error(msg, FAILED);
        }
        if is_get {
            let props = device_props(&a, device, discovering);
            if renamed(device, discovering).is_some() {
                state.renamed_reads.push(id);
            }
            return get(props);
        }
        match member.as_str() {
            "Connect" => {
                state.log.push(format!("Connect {id}"));
                if std::mem::take(&mut device.raced) {
                    device.connected = true;
                    return error(msg, ALREADY_CONNECTED);
                }
                if off {
                    return error(msg, NOT_READY);
                }
                if std::mem::take(&mut device.raced_up) {
                    device.connected = true;
                    let mut changed = PropMap::new();
                    put(&mut changed, "Connected", true);
                    emit(conn, &path, "org.bluez.Device1", changed);
                    return Some(msg.method_return());
                }
                if device.connected {
                    return Some(msg.method_return());
                }
                if device.pending.is_some() && device.busy_as_failed {
                    return error(msg, ALREADY_FAILED);
                }
                if device.pending.is_some() {
                    return error(msg, IN_PROGRESS);
                }
                if let Some(refusal) = device.refuse_connect {
                    return error(msg, refusal);
                }
                device.pending = Some(Pending {
                    done: Some(msg.method_return()),
                    cancelled: error(msg, FAILED),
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
                if let Some(cancelled) = device.pending.take().and_then(|p| p.cancelled) {
                    let _ = conn.send(cancelled);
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
    // A registration is released whatever became of the link.
    if member == "StopNotify" {
        state.log.push(format!("StopNotify {id}"));
        if std::mem::take(&mut device.acquired) {
            state.log.push(format!("acquired socket closed {id}"));
        }
        if !device.notifying.remove(&client) {
            return error(msg, NO_NOTIFY);
        }
        if device.lose_stop_reply > 0 {
            device.lose_stop_reply -= 1;
            return error(msg, NO_REPLY);
        }
        return Some(msg.method_return());
    }
    // Every attempt, refused or not.
    if member == "WriteValue" {
        state.log.push(format!("WriteValue {id}"));
    }
    if !device.connected {
        return error(msg, NOT_CONNECTED);
    }
    match member.as_str() {
        "StartNotify" => {
            state.log.push(format!("StartNotify {id}"));
            if device.acquired {
                return error(msg, NOT_PERMITTED);
            }
            if device.notify_ambiguous > 0 {
                device.notify_ambiguous -= 1;
                device.notifying.insert(client);
                return error(msg, NO_REPLY);
            }
            if device.refuse_notify > 0 {
                if device.refuse_notify != u32::MAX {
                    device.refuse_notify -= 1;
                }
                return error(msg, NOT_AUTHORIZED);
            }
            if !device.notifying.insert(client) {
                return error(msg, IN_PROGRESS);
            }
            device.first_notify.get_or_insert_with(Instant::now);
            let due = Instant::now() + device.notify_delay;
            state.delayed.push((due, msg.method_return()));
            return None;
        }
        "WriteValue" => {
            if device.refuse_write > 0 {
                device.refuse_write -= 1;
                return error(msg, FAILED);
            }
            let value: Vec<u8> = msg.get1().unwrap_or_default();
            let start = value.get(4) == Some(&1);
            let hex: String = value.iter().map(|b| format!("{b:02x}")).collect();
            state.log.push(format!("written {id} {} {hex}", c.2));
            if start && let Some(rate) = value.get(..4) {
                let rate = u32::from_le_bytes(rate.try_into().unwrap_or_default());
                device.asked_period = (rate > 0).then(|| Duration::from_secs(1) / rate);
            }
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
