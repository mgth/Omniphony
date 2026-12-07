//! The live-state handoff, on every way a listener gives up its port.
//!
//! The invariant: what a listener accepted before it released its port is
//! handed over before whoever takes the port reads its configuration, and it
//! is handed over once. A successor in the same process (mpv creates the new
//! track's engine before it destroys the old one) reads as soon as it binds,
//! so there the listener thread itself writes the handoff before it lets go.

use super::test_support::{SERIAL, listening_sender};
use super::*;
use renderer::config::{Config, live_sidecar_path};
use renderer::test_support::fixture_control;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// A directory for one test's `config.yaml` and sidecar, removed on drop
/// along with what this process cached of the sidecar.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("orender-handoff-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn config(&self) -> PathBuf {
        self.0.join("config.yaml")
    }

    fn sidecar(&self) -> PathBuf {
        live_sidecar_path(&self.config())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        renderer::config::clear_live_overlay_cache(&self.config());
        let _ = std::fs::remove_dir_all(&self.0);
        // Whatever the test left in the registry points at a dropped sender.
        *LOCAL_RX_RELEASE.lock().unwrap() = None;
    }
}

/// A listening sender on a control that saves next to `scratch`'s config.
fn listener(scratch: &Scratch) -> (Arc<RendererControl>, OscSender, u16) {
    let control = fixture_control();
    control.set_config_path(scratch.config());
    let (sender, port) = listening_sender(&control);
    (control, sender, port)
}

/// An unsaved edit, as the dispatch thread leaves one.
fn edit_rear(control: &RendererControl, value: f32) {
    control.live.write().room_ratio_rear = value;
    control.mark_dirty();
}

/// The rear room ratio a sidecar holds, `None` when there is no sidecar.
fn rear_in(sidecar: &Path) -> Option<f32> {
    if !sidecar.exists() {
        return None;
    }
    Config::load(sidecar)
        .expect("the sidecar parses")
        .render
        .and_then(|render| render.room_ratio_rear)
}

/// What a successor that now holds the port starts from: the read
/// `Engine::from_paths` does, which consumes the sidecar.
fn successor_reads(scratch: &Scratch) -> (Option<f32>, bool) {
    let (config, restored) = Config::load_or_default_with_live(&scratch.config());
    (
        config.render.and_then(|render| render.room_ratio_rear),
        restored,
    )
}

fn rear_control(value: f32) -> Vec<u8> {
    rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: osc_contract::CONTROL_ROOM_RATIO_REAR.to_string(),
        args: vec![rosc::OscType::Float(value)],
    }))
    .unwrap()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The track switch: the successor takes the port through the same-process
/// fast path and reads its configuration at once, while the engine it
/// replaces is still alive. It starts from the edit that engine accepted,
/// and that engine's later teardown writes nothing more: not over what the
/// successor consumed, not for an unrelated later start.
#[test]
fn a_same_process_successor_reads_the_predecessor_handoff() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("successor");
    let (control, sender, port) = listener(&scratch);

    // An edit accepted over OSC, unguarded, and not saved.
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .send_to(&rear_control(3.75), ("127.0.0.1", port))
        .unwrap();
    wait_until("the edit to be applied", || {
        control.live.read().room_ratio_rear == 3.75
    });
    assert!(
        control.config_dirty.load(Ordering::Relaxed),
        "an accepted edit is unsaved state"
    );

    let asked = Instant::now();
    let taken = bind_rx_socket(port, true, YIELD_REBIND_BUDGET).expect("the port is handed over");
    let waited = asked.elapsed();
    // The handoff is on disk by the time the port is: no later than that.
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75));
    assert!(sender.guard_gate.is_closed(), "left open by the handoff");
    assert!(
        waited < LOCAL_RELEASE_GRACE,
        "the handoff kept the successor waiting {waited:?}"
    );
    assert_eq!(successor_reads(&scratch), (Some(3.75), true));
    assert!(!scratch.sidecar().exists(), "consumed by the successor");

    // The superseded engine drifts on (nothing reaches it over OSC any more)
    // and is destroyed. It is still the registry's entry here, as when the
    // successor fails before it starts a listener of its own.
    edit_rear(&control, 9.0);
    drop(sender);
    assert!(
        !scratch.sidecar().exists(),
        "a second handoff, of a state the successor never saw"
    );
    // A later read in this process (a decoder-less fallback after the
    // successor failed to start) still gets what was handed over.
    assert_eq!(successor_reads(&scratch), (Some(3.75), true));
    drop(taken);
}

/// The same once the successor has a listener of its own on the port: the
/// superseded sender is no longer the registry's entry when it is dropped.
#[test]
fn a_superseded_drop_writes_no_second_handoff() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("superseded");
    let (control, sender, port) = listener(&scratch);
    edit_rear(&control, 3.75);

    let successor_control = fixture_control();
    let mut successor = super::test_support::test_sender();
    successor.attach_renderer_control(Arc::clone(&successor_control));
    successor.start_listener(port, true).unwrap();
    assert!(successor.is_listening(), "took the port from the listener");
    assert_eq!(successor_reads(&scratch), (Some(3.75), true));

    edit_rear(&control, 9.0);
    drop(sender);
    assert!(!scratch.sidecar().exists());
    assert!(
        LOCAL_RX_RELEASE
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|entry| Arc::ptr_eq(entry, &successor.local_release)),
        "the successor's entry is left alone"
    );
    drop(successor);
}

/// A guarded bundle is being applied when the successor asks for the port:
/// the port is not released until the bundle is done, and the handoff holds
/// all of it.
#[test]
fn a_bundle_in_flight_is_handed_over_whole() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("in-flight");
    let (control, sender, port) = listener(&scratch);
    edit_rear(&control, 2.0);

    // The dispatch thread's hold on the gate, from a bundle's check to its
    // last control.
    let applying = sender.guard_gate.applying();
    let successor = std::thread::spawn(move || bind_rx_socket(port, true, YIELD_REBIND_BUDGET));
    // Long enough for the listener to see its stop flag (200 ms poll) and
    // reach the gate, short of the grace.
    std::thread::sleep(Duration::from_millis(450));
    assert!(!successor.is_finished(), "the port was released mid-bundle");
    assert_eq!(rear_in(&scratch.sidecar()), None, "captured mid-bundle");

    // The bundle's last control lands.
    edit_rear(&control, 3.75);
    drop(applying);

    let taken = successor.join().unwrap().expect("the port is handed over");
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75));
    assert!(sender.guard_gate.is_closed());
    drop(taken);
    drop(sender);
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75), "written once");
}

/// The old side cannot hand over in time (here: a bundle that never ends).
/// The successor's wait is bounded: the grace, then the yield budget, and it
/// goes on without the port. It never sees a state captured too early; the
/// handoff, when the listener gets to it, is written once and stays for the
/// next start, as a quit's does.
#[test]
fn a_successor_does_not_wait_past_its_budget_for_the_handoff() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("budget");
    let (control, sender, port) = listener(&scratch);
    edit_rear(&control, 3.75);

    let applying = sender.guard_gate.applying();
    let budget = Duration::from_millis(200);
    let asked = Instant::now();
    let refused = bind_rx_socket(port, true, budget).expect_err("the listener holds the port");
    let waited = asked.elapsed();
    assert_eq!(refused.kind(), std::io::ErrorKind::AddrInUse);
    // The grace, then the yield dance: its budget and the two waits for a
    // yield reply (500 ms each, one per request sent), as for any holder
    // that does not let go.
    let bound = LOCAL_RELEASE_GRACE + budget + 2 * Duration::from_millis(500);
    assert!(
        waited < bound + Duration::from_millis(1500),
        "waited {waited:?} for a handoff that did not come"
    );
    assert_eq!(rear_in(&scratch.sidecar()), None);
    // The successor went on from the file.
    assert_eq!(successor_reads(&scratch), (None, false));

    drop(applying);
    wait_until("the late handoff", || sender.local_release.is_handed_off());
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75));
    edit_rear(&control, 9.0);
    drop(sender);
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75), "written once");
}

/// No successor: the teardown hands the state over, as it always did.
#[test]
fn a_drop_without_a_successor_hands_over_once() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("drop");
    let (control, sender, port) = listener(&scratch);
    edit_rear(&control, 3.75);

    drop(sender);
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75));
    // The port went with it, after the write.
    drop(UdpSocket::bind(("0.0.0.0", port)).expect("the port is free"));
}

/// A standby hands over before it releases the port, once: the taker owns
/// the live state from there. Neither a resume that cannot rebind (the taker
/// still holds the port) followed by standing by again, nor a teardown while
/// standing by, puts the pre-standby state back on disk over what the taker
/// saved or handed back since.
#[test]
fn a_standby_hands_over_once_until_it_holds_the_port_again() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("standby");
    let (control, mut sender, port) = listener(&scratch);
    edit_rear(&control, 3.75);

    sender.enter_standby();
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75));
    assert!(!sender.is_listening());

    // The taker consumed it and holds the port, deaf to the yield request.
    let taker = UdpSocket::bind(("0.0.0.0", port)).expect("the standby released the port");
    assert_eq!(successor_reads(&scratch), (Some(3.75), true));
    renderer::config::clear_live_overlay_cache(&scratch.config());

    sender.resume().expect("a busy port is not an error");
    assert!(!sender.is_listening(), "the taker holds the port");
    sender.enter_standby();
    assert_eq!(rear_in(&scratch.sidecar()), None, "a standby retry");

    drop(sender);
    assert_eq!(rear_in(&scratch.sidecar()), None, "a teardown in standby");
    drop(taker);
}

/// A standby that does get its port back listens anew: what it accepts from
/// then on is handed over like any listener's, to a same-process successor
/// or by its teardown.
#[test]
fn a_resumed_listener_hands_over_afresh() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("resumed");
    let (control, mut sender, port) = listener(&scratch);
    edit_rear(&control, 3.75);

    sender.enter_standby();
    // The taker changed nothing and left: nothing to adopt on resume.
    assert_eq!(successor_reads(&scratch), (Some(3.75), true));
    renderer::config::clear_live_overlay_cache(&scratch.config());
    let before = control.profile_generation();
    sender.resume().expect("resume");
    assert!(sender.is_listening());
    // The resumed listener first re-reads the configuration; an edit it
    // accepts comes after that.
    wait_until("the resumed listener to adopt", || {
        control.profile_generation() != before
    });

    edit_rear(&control, 4.5);
    let taken = bind_rx_socket(port, true, YIELD_REBIND_BUDGET).expect("the port is handed over");
    assert_eq!(rear_in(&scratch.sidecar()), Some(4.5));
    drop(taken);
    drop(sender);
}
