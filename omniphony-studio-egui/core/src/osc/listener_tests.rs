//! What the running listener does by itself: what it holds back, shows, asks
//! for again, and lets go of when the renderer changes or Studio closes.

use super::issued_tests::{Bench, PATIENCE, capabilities, complete, gain_state, message, plain};
use super::*;
use crate::osc_contract as contract;

const RATE: i32 = 48_000;

/// Where the listener is in the sound.
fn heard(position: i64) -> OscPacket {
    let args = vec![OscType::Long(position), OscType::Int(RATE)];
    message(contract::PLAYOUT_HEARD, args)
}

/// Where the sound is that the levels after it describe.
fn block(position: i32) -> OscPacket {
    let args = vec![OscType::Long(position.into())];
    message(contract::PLAYOUT_BLOCK, args)
}

fn level() -> OscPacket {
    let address = format!("{}master", contract::METER_PREFIX);
    message(&address, vec![OscType::Float(-20.0), OscType::Float(-30.0)])
}

fn level_shown(live: &Live) -> bool {
    live.app.master_level.is_some()
}

fn following_the_sound() -> Bench {
    Bench::started(true, |_| Arc::new(|| {}))
}

/// What was shown, frame by frame: `None` where the model was locked.
pub(super) type Frames<T> = Arc<Mutex<Vec<Option<T>>>>;

/// A view that reads the model each time it is told to. Nothing else may lock
/// the model meanwhile. Never waiting for it: this runs on the listener's
/// thread, which would wait for itself if it told the view with the model
/// locked.
pub(super) fn watching<T: Send + 'static>(
    live: &SharedLive,
    read: fn(&Live) -> T,
) -> (Waker, Frames<T>) {
    let (live, frames) = (live.clone(), Frames::default());
    let seen = frames.clone();
    let waker = Arc::new(move || {
        let frame = live.try_lock().ok().map(|live| read(&live));
        seen.lock().unwrap().push(frame);
    });
    (waker, frames)
}

fn watched<T: Send + 'static>(playout_sync: bool, read: fn(&Live) -> T) -> (Bench, Frames<T>) {
    let mut frames = Frames::default();
    let bench = Bench::started(playout_sync, |live| {
        let (waker, seen) = watching(live, read);
        frames = seen;
        waker
    });
    (bench, frames)
}

/// Until the last frame shows `expected`: how many there were.
pub(super) fn until_shown<T: PartialEq>(frames: &Frames<T>, expected: T) -> usize {
    let (deadline, expected) = (Instant::now() + PATIENCE, Some(expected));
    loop {
        let (count, locked, shown) = {
            let frames = frames.lock().unwrap();
            let locked = frames.iter().any(Option::is_none);
            (frames.len(), locked, frames.last() == Some(&expected))
        };
        assert!(!locked, "the view is told with the model locked");
        if shown {
            return count;
        }
        assert!(Instant::now() < deadline, "never shown");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Longer than a test waits for anything: who waits with it is told, or the
/// test fails.
const WITHOUT_END: Duration = Duration::from_secs(600);

/// What `wait`, which blocks, comes back with. On a thread of its own: one that
/// is never told is left behind, and the test fails.
fn waiting<T: Send + 'static>(wait: impl FnOnce() -> T + Send + 'static) -> impl FnOnce() -> T {
    let (tell, told) = std::sync::mpsc::channel();
    let (begin, begun) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        begin.send(()).unwrap();
        let _ = tell.send(wait());
    });
    begun.recv().unwrap();
    move || told.recv_timeout(PATIENCE).expect("told in time")
}

impl Bench {
    /// A level a second ahead of the sound, which the clock alone never
    /// reaches: held, when the state beside it is shown.
    fn hold_a_level(&self) {
        self.say(vec![heard(0), block(RATE), level(), gain_state(0.5)]);
        self.until("its gain", |live| live.app.master_gain == Some(0.5));
        assert!(!level_shown(&self.live.lock().unwrap()), "not heard yet");
    }

    fn reconnect(&self, target: SocketAddr) {
        let before = self.live.lock().unwrap().snapshot_epoch;
        let request = 1;
        self.tx
            .send(Control::Reconnect { target, request })
            .unwrap();
        self.until("reset", |live| live.snapshot_epoch != before);
    }

    /// The listener's next request to `address`.
    fn request(&self, address: &str) -> OscMessage {
        let deadline = Instant::now() + PATIENCE;
        loop {
            assert!(Instant::now() < deadline, "never: {address}");
            let message = self.any_message();
            if message.addr == address {
                return message;
            }
        }
    }

    fn any_message(&self) -> OscMessage {
        self.renderer.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut buf = [0; 4096];
        let n = self.renderer.recv(&mut buf).expect("a request");
        plain(Some(decoder::decode_udp(&buf[..n]).unwrap().1))
    }
}

/// Nothing is received when its time comes.
#[test]
fn what_is_held_is_shown_once_it_is_heard() {
    let (bench, frames) = watched(true, level_shown);
    bench.say(vec![heard(0), block(RATE / 50), level()]);
    until_shown(&frames, true);
}

#[test]
fn what_is_held_is_shown_once_the_sound_is_not_followed() {
    let bench = following_the_sound();
    bench.hold_a_level();
    let enabled = false;
    bench.tx.send(Control::SetPlayoutSync { enabled }).unwrap();
    bench.until("the level", level_shown);
}

/// Another renderer's sound, or the same one's that started again.
#[test]
fn what_is_held_goes_with_the_renderer_it_came_from() {
    for reconnected in [true, false] {
        let mut bench = following_the_sound();
        let ack = |epoch| message(contract::HEARTBEAT_ACK, vec![OscType::Int(epoch)]);
        bench.say(vec![ack(7)]);
        bench.hold_a_level();
        if reconnected {
            bench.reconnect(bench.renderer.local_addr().unwrap());
        } else {
            bench.say(vec![ack(8)]);
            bench.until("the next", |live| live.app.producer_epoch == Some(8));
        }
        // What is still held then is shown.
        let enabled = false;
        bench.tx.send(Control::SetPlayoutSync { enabled }).unwrap();
        bench.nothing_comes("no command was given");
        assert!(!level_shown(&bench.live.lock().unwrap()), "{reconnected}");
    }
}

/// The last change is shown though no packet follows it, and the model is not
/// locked when the view is told.
#[test]
fn a_burst_is_shown_to_its_end_in_few_frames() {
    const BURST: u16 = 100;
    let begun = Instant::now();
    let (bench, frames) = watched(false, |live| live.app.master_gain);
    for step in 1..=BURST {
        bench.say(vec![gain_state(f32::from(step) / 1000.0)]);
    }
    let last = Some(f64::from(f32::from(BURST) / 1000.0));
    let frames = until_shown(&frames, last) as u128;
    let most = begun.elapsed().as_micros() / REPAINT_COALESCE.as_micros() + 1;
    assert!(frames <= most, "{frames} frames, {most} at most");
}

#[test]
fn the_metering_choice_is_sent_at_once_and_with_every_registration() {
    let bench = Bench::new();
    bench.request(contract::REGISTER);
    let choice = |m: OscMessage| (m.addr, m.args);
    let of = |on| {
        (
            contract::CONTROL_METERING.to_owned(),
            vec![OscType::Int(on)],
        )
    };
    assert_eq!(choice(bench.any_message()), of(0));
    // From here on, only a loss makes it register again.
    bench.say(vec![capabilities(), complete()]);
    bench.until("its state", |live| live.app.osc_snapshot_ready);
    let enabled = true;
    bench.tx.send(Control::SetMetering { enabled }).unwrap();
    let deadline = Instant::now() + PATIENCE;
    while choice(bench.request(contract::CONTROL_METERING)) != of(1) {
        assert!(Instant::now() < deadline, "not sent");
    }
    bench.say(vec![message(contract::HEARTBEAT_UNKNOWN, vec![])]);
    bench.request(contract::REGISTER);
    assert_eq!(choice(bench.any_message()), of(1));
}

/// Nobody answers, as when no renderer runs: once as it starts, then no more
/// often than the interval. Once it has come, never again.
#[test]
fn the_state_is_asked_for_until_it_comes() {
    let begun = Instant::now();
    let mut bench = Bench::new();
    for before in 0..3 {
        let how = bench.asked_again(before, "it has not come");
        assert_eq!(how, contract::REGISTER);
        let intervals = begun.elapsed().as_millis() / SNAPSHOT_REQUEST_INTERVAL.as_millis();
        assert!(before as u128 <= intervals, "{intervals} intervals by now");
    }
    bench.say(vec![capabilities(), complete()]);
    bench.until("its state", |live| live.app.osc_snapshot_ready);
    // What was asked before it came is counted, however late it is read.
    let asked = bench.asked_by_now();
    assert!(bench.next(SNAPSHOT_REQUEST_INTERVAL).is_none());
    assert_eq!(bench.asked_by_now(), asked, "asked again once it has come");
}

/// Another machine's state is not the renderer's. Not on macOS, where 127.0.0.2,
/// which stands for that machine, is not configured.
#[cfg(not(target_os = "macos"))]
#[test]
fn only_the_renderers_address_is_listened_to() {
    let mut bench = Bench::new();
    let other = UdpSocket::bind(("127.0.0.2", 0)).unwrap();
    let bytes = encoder::encode(&gain_state(0.25)).unwrap();
    other.send_to(&bytes, bench.studio).unwrap();
    bench.nothing_comes("no command was given");
    assert_eq!(bench.shown_gain(), None);
    let heard = bench.stats.packets.load(Ordering::Relaxed);
    assert_eq!(heard, bench.said.get());
}

/// The renderer would take the rest of it for a transfer it knows nothing of.
#[test]
fn an_upload_does_not_go_on_across_a_registration() {
    for forgotten in [true, false] {
        let mut bench = Bench::new();
        bench.say_guarding(7, 1);
        bench.until_known();
        let transfer = bench.stats.upload_link.begin();
        let part = |first, address| Control::SendUpload {
            transfer,
            first,
            address,
            args: Vec::new(),
            bytes: 10,
        };
        assert!(bench.stats.send_window.reserve(20, PATIENCE));
        let between = if forgotten {
            let release = Vec::new();
            Control::Forgotten { release }
        } else {
            let (target, request) = (bench.renderer.local_addr().unwrap(), 1);
            Control::Reconnect { target, request }
        };
        let tx = bench.tx.clone();
        tx.pinned(|| {
            let begin = part(true, contract::CONTROL_FILE_UPLOAD_BEGIN);
            tx.send(begin).unwrap();
            tx.send(between).unwrap();
            let chunk = part(false, contract::CONTROL_FILE_UPLOAD_CHUNK);
            tx.send(chunk).unwrap();
        });
        let stats = bench.stats.clone();
        let fate = waiting(move || stats.upload_link.settled(transfer, 2, WITHOUT_END));
        assert_eq!(fate(), UploadFate::LinkLost);
        assert_eq!(bench.stats.send_window.queued(), 0, "sent or not");
        assert!(bench.next(PATIENCE).is_some(), "its beginning");
        let asked = bench.asked.len();
        bench.nothing_comes("the rest of it");
        assert!(bench.asked.len() > asked, "no registration");
    }
}

#[test]
fn a_reconnection_says_nothing_of_the_renderer_before() {
    let bench = Bench::new();
    bench.say(vec![message(contract::HEARTBEAT_ACK, vec![])]);
    bench.until_registered(true);
    let goodbye = bench.stats.goodbye.at();
    assert_eq!(goodbye, None);
    bench.stats.goodbye.heard(Instant::now());
    let (other, _tcp) = test_ports::datagram_renderer();
    let target = other.local_addr().unwrap();
    bench.reconnect(target);
    assert_eq!(bench.stats.goodbye.at(), None);
    assert_eq!(*bench.stats.target.lock().unwrap(), Some(target));
    assert!(!bench.stats.registered.load(Ordering::Relaxed));
}

/// The stream of a pairing that is forgotten: the session is over, and so is
/// the upload sent under it, which would begin again without authentication.
#[test]
fn a_forgotten_pairing_ends_the_session_and_its_upload() {
    let engine = secure::tests::engine(1);
    let stats = OscStats::new();
    let pairing = secure::Pairing {
        host: "127.0.0.1".into(),
        port: engine.addr.port(),
        token: "kept-token".into(),
        name: "studio".into(),
        role: "admin".into(),
        fingerprint: engine.fingerprint.clone(),
    };
    stats.remote.insert(engine.addr, pairing);
    stats.remote.hold(engine.addr);
    let state = crate::model::app_state::AppState::new(Vec::new());
    let (_, _tx, mut worker) = spawn_listener(
        Arc::new(Mutex::new(Live::new(state))),
        Arc::new(|| {}),
        stats.clone(),
        ListenerConfig {
            listen_port: 0,
            register: Some(engine.addr),
            metering: false,
            playout_sync: false,
        },
    )
    .unwrap();
    let until = |up: bool| {
        let deadline = Instant::now() + PATIENCE;
        let is = |flag: &AtomicBool| flag.load(Ordering::Relaxed) == up;
        while !(is(&stats.registered) && is(&stats.stream_link)) {
            assert!(Instant::now() < deadline, "never: up {up}");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    until(true);
    let ticket = stats.upload_link.ticket(Setting::ObjectClip);
    let transfer = stats.upload_link.begin_as(ticket).unwrap();
    let upload = stats.clone();
    let fate = waiting(move || upload.upload_link.settled(transfer, 1, WITHOUT_END));
    assert!(stats.remote.remove(engine.addr));
    assert_eq!(fate(), UploadFate::Superseded);
    assert_eq!(stats.upload_link.begin_as(ticket), None);
    until(false);
    worker.shutdown();
}

/// Whoever waits for the listener is told that it stops: for room to send, or
/// for what became of an upload.
#[test]
fn a_listener_that_stops_keeps_nobody_waiting() {
    let mut bench = Bench::new();
    bench.say(vec![message(contract::HEARTBEAT_ACK, vec![])]);
    bench.until_registered(true);
    let stats = bench.stats.clone();
    let transfer = stats.upload_link.begin();
    assert!(stats.send_window.reserve(SEND_WINDOW_BYTES, PATIENCE));
    let (window, upload) = (stats.clone(), stats.clone());
    let room = waiting(move || window.send_window.reserve(1, WITHOUT_END));
    let fate = waiting(move || upload.upload_link.settled(transfer, 1, WITHOUT_END));
    // Nothing tells that a thread has reached its wait, only that it is about
    // to. One that gets there after the stop is answered at once: this pause
    // can be too short to show a wake-up that is missing, never fail without
    // one.
    std::thread::sleep(Duration::from_millis(100));
    bench.worker.shutdown();
    assert!(!room(), "no room will come");
    assert_eq!(fate(), UploadFate::Stalled);
    assert!(!stats.registered.load(Ordering::Relaxed));
    assert_eq!(stats.send_window.queued(), 0, "nothing is waited for");
    assert!(!stats.upload_link.steady(transfer));
}
