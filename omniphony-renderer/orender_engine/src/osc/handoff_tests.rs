//! The live-state handoff, on every way a listener gives up its port.
//!
//! The invariant: what a listener accepted before it released its port is
//! handed over before whoever takes the port reads its configuration, and it
//! is handed over once. A successor in the same process (mpv creates the new
//! track's engine before it destroys the old one) reads as soon as it binds,
//! so there the listener thread itself writes the handoff before it lets go.

use super::test_support::{SERIAL, listening_sender, test_sender};
use super::*;
use renderer::config::{Config, live_sidecar_path};
use renderer::live_params::ProfilesInfo;
use renderer::test_support::{TempDir, fixture_control};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// A directory for one test's `config.yaml` and sidecar, removed on drop
/// along with what this process cached of the sidecar.
struct Scratch(TempDir);

impl Scratch {
    fn new(tag: &str) -> Self {
        Self(TempDir::new(&format!("orender-handoff-{tag}")))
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

/// A successor in this process taking `port` through the fast path, as an
/// engine's `negotiate_rx_port` or `start_listener` does.
fn take_port(port: u16, budget: Duration) -> std::io::Result<UdpSocket> {
    bind_rx_socket(Ipv4Addr::LOCALHOST, port, true, budget)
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

    // An edit accepted over OSC, and not saved.
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .send_to(&rear_control(3.75), ("127.0.0.1", port))
        .unwrap();
    // The value is applied before the dispatcher marks it unsaved.
    wait_until("the edit to be applied and marked unsaved", || {
        control.live.read().room_ratio_rear == 3.75 && control.config_dirty.load(Ordering::Relaxed)
    });

    let asked = Instant::now();
    let taken = take_port(port, YIELD_REBIND_BUDGET).expect("the port is handed over");
    let waited = asked.elapsed();
    // The handoff is on disk by the time the port is: no later than that.
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75));
    // A track switch is not held up: one config write on the old side, far
    // from the seconds of the yield path's budget (loose for slow runners).
    assert!(
        waited < YIELD_REBIND_BUDGET / 2,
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
    assert!(successor.is_listening(), "the successor keeps the port");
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

/// The old side cannot hand over in time (here: its capture is held up).
/// The successor's wait is bounded: the grace, then the yield budget, and it
/// goes on without the port. It never sees a state captured too early; the
/// handoff, when the listener gets to it, is written once and stays for the
/// next start, as a quit's does. (A known limit: a successor that gave up
/// and binds the port later has read the file, and that next start restores
/// this older state over whatever it ran.)
#[test]
fn a_successor_does_not_wait_past_its_budget_for_the_handoff() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("budget");
    let (control, sender, port) = listener(&scratch);
    edit_rear(&control, 3.75);

    // A capture in progress elsewhere: the listener waits for it before it
    // writes its own, and keeps the port meanwhile.
    let held = sender
        .local_release
        .handed_off
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let budget = Duration::from_millis(200);
    let asked = Instant::now();
    let refused = take_port(port, budget).expect_err("the listener holds the port");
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

    drop(held);
    wait_until("the late handoff", || sender.local_release.is_handed_off());
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75));
    edit_rear(&control, 9.0);
    drop(sender);
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75), "written once");
}

/// A sender restarting its own listener on its port is not a release: it
/// writes nothing, and what the new listener has accepted is handed over
/// when the port does go to a successor.
#[test]
fn a_listener_restarted_by_its_sender_is_not_a_release() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("restarted");
    let (control, mut sender, port) = listener(&scratch);
    edit_rear(&control, 3.75);

    sender.start_listener(port, false).unwrap();
    assert!(sender.is_listening(), "the sender's own port, bound again");
    assert_eq!(rear_in(&scratch.sidecar()), None, "not a handoff");

    edit_rear(&control, 4.5);
    let taken = take_port(port, YIELD_REBIND_BUDGET).expect("the port is handed over");
    assert_eq!(rear_in(&scratch.sidecar()), Some(4.5));
    drop(taken);
    drop(sender);
}

/// No successor: the teardown hands the state over, as it always did.
#[test]
fn a_drop_without_a_successor_hands_over() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("drop");
    let (control, sender, port) = listener(&scratch);
    edit_rear(&control, 3.75);

    drop(sender);
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75));
    // The port went with it, after the write.
    drop(UdpSocket::bind(("127.0.0.1", port)).expect("the port is free"));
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
    // On the listener's own address: Windows lets a wildcard socket share
    // a port with a specific one.
    let taker = UdpSocket::bind(("127.0.0.1", port)).expect("the standby released the port");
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

/// A clean host of the file's own profile hands nothing over as it stands
/// by, and that counts as its handoff too: once the taker switched the file
/// to another profile and left clean, neither a standby retry nor a
/// teardown while standing by hands the pre-standby profile back, which the
/// next start would otherwise run instead of the one the file has active.
#[test]
fn a_clean_standby_does_not_hand_its_profile_back_after_a_switch() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("clean-standby-switch");
    let file = |active: &str| {
        let other = if active == "a" { "b" } else { "a" };
        let mut file = Config {
            active_profile: Some(active.into()),
            render: Some(Default::default()),
            ..Default::default()
        };
        file.profiles.insert(other.into(), Default::default());
        file.save(&scratch.config()).unwrap();
    };
    file("a");
    let (control, mut sender, port) = listener(&scratch);
    control.set_profiles_info(Config::load(&scratch.config()).unwrap().profiles_info());
    control.set_config_status(Some("loaded".into()));

    sender.enter_standby();
    assert!(
        !scratch.sidecar().exists(),
        "a clean host of the file's profile"
    );

    // The taker switches the file to b and quits clean, leaving the port
    // held a moment longer: the resume fails and the host stands by again.
    let taker = UdpSocket::bind(("127.0.0.1", port)).expect("the standby released the port");
    file("b");
    sender.resume().expect("a busy port is not an error");
    assert!(!sender.is_listening(), "the taker holds the port");
    sender.enter_standby();
    assert!(!scratch.sidecar().exists(), "a standby retry");
    drop(sender);
    assert!(!scratch.sidecar().exists(), "a teardown in standby");
    drop(taker);
    let (config, _) = Config::load_or_default_with_live(&scratch.config());
    assert_eq!(config.active_profile_name(), "b", "the file's profile runs");
}

/// A standby that does get its port back listens anew: what it accepts from
/// then on is handed over like any listener's, to a same-process successor.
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
    // Returns once the resumed listener has adopted what there was to adopt;
    // an edit it accepts comes after that.
    sender.resume().expect("resume");
    assert!(sender.is_listening());

    edit_rear(&control, 4.5);
    let taken = take_port(port, YIELD_REBIND_BUDGET).expect("the port is handed over");
    assert_eq!(rear_in(&scratch.sidecar()), Some(4.5));
    drop(taken);
    drop(sender);
}

/// A same-process request for the port while this sender stands by (the
/// port then held by another process): it is asked of a listener that is
/// gone, so the listener the sender resumes with neither stops at once nor
/// hands over then. It listens, and hands over when the port does go.
#[test]
fn a_request_made_during_a_standby_is_not_asked_of_the_resumed_listener() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("standby-request");
    let (control, mut sender, port) = listener(&scratch);
    edit_rear(&control, 3.75);
    sender.enter_standby();
    assert_eq!(successor_reads(&scratch), (Some(3.75), true));
    renderer::config::clear_live_overlay_cache(&scratch.config());

    // Another process holds the port; a successor of this process asks for
    // it and gives up.
    let taker = UdpSocket::bind(("127.0.0.1", port)).expect("the standby released the port");
    take_port(port, Duration::from_millis(200)).expect_err("the taker keeps the port");
    drop(taker);

    sender.resume().expect("resume");
    assert!(sender.is_listening());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(rear_in(&scratch.sidecar()), None, "handed over unasked");
    UdpSocket::bind(("127.0.0.1", port)).expect_err("the resumed listener keeps its port");

    edit_rear(&control, 4.5);
    let taken = take_port(port, YIELD_REBIND_BUDGET).expect("the port is handed over");
    assert_eq!(rear_in(&scratch.sidecar()), Some(4.5));
    drop(taken);
    drop(sender);
}

/// A standby and a teardown stop the listener before the live state is
/// captured, so that an edit the listener accepts meanwhile is in the
/// handoff and none comes after it: the capture waits (here: held up) with
/// the stop flag already raised, and the port still held.
#[test]
fn a_standby_and_a_teardown_stop_the_listener_before_capturing() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for teardown in [false, true] {
        let scratch = Scratch::new(if teardown {
            "capture-drop"
        } else {
            "capture-standby"
        });
        let (control, mut sender, port) = listener(&scratch);
        edit_rear(&control, 3.75);
        let release = Arc::clone(&sender.local_release);
        let stop = Arc::clone(&sender.listener_stop);

        let held = release.handed_off.lock().unwrap_or_else(|e| e.into_inner());
        let leaving = std::thread::spawn(move || {
            if teardown {
                drop(sender);
            } else {
                sender.enter_standby();
                drop(sender);
            }
        });
        wait_until("the listener to be stopped before the capture", || {
            stop.load(Ordering::Acquire)
        });
        assert!(!leaving.is_finished(), "left without capturing");
        UdpSocket::bind(("127.0.0.1", port)).expect_err("the port is held until the capture");
        drop(held);
        leaving.join().unwrap();
        assert_eq!(
            rear_in(&scratch.sidecar()),
            Some(3.75),
            "teardown: {teardown}"
        );
    }
}

/// A reload's teardown discards the live state (`keep_live` false): it
/// hands nothing over, not even when a successor's request coincides with
/// it, and the sender's later drop does not write it either.
#[test]
fn a_reload_teardown_hands_nothing_over() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for requested in [false, true] {
        let scratch = Scratch::new("reload");
        let (control, sender, port) = listener(&scratch);
        edit_rear(&control, 3.75);
        if requested {
            // A successor asked for the port just as the reload began.
            sender
                .local_release
                .handoff_requested
                .store(true, Ordering::Release);
        }

        sender.release_port(false);
        drop(UdpSocket::bind(("127.0.0.1", port)).expect("the reload released the port"));
        assert_eq!(
            rear_in(&scratch.sidecar()),
            None,
            "reload, request pending: {requested}"
        );

        drop(sender);
        assert_eq!(
            rear_in(&scratch.sidecar()),
            None,
            "drop after a reload, request pending: {requested}"
        );
    }
}

/// A clean host running another profile than the file's active one hands
/// over which profile it runs (`live_saved`): to a same-process successor
/// before it lets go of the port, and once. The successor runs that
/// profile, saved; the old engine's teardown writes nothing more.
#[test]
fn a_clean_host_of_another_profile_hands_it_to_a_successor() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("clean-profile");
    let mut file = Config {
        active_profile: Some("b".into()),
        render: Some(Default::default()),
        ..Default::default()
    };
    file.profiles.insert("a".into(), Default::default());
    file.save(&scratch.config()).unwrap();
    let (control, sender, port) = listener(&scratch);
    control.set_profiles_info(ProfilesInfo {
        active: "a".into(),
        names: vec!["a".into(), "b".into()],
    });
    assert!(!control.config_dirty.load(Ordering::Relaxed));

    let taken = take_port(port, YIELD_REBIND_BUDGET).expect("the port is handed over");
    let (config, restored) = Config::load_or_default_with_live(&scratch.config());
    assert_eq!(config.active_profile_name(), "a", "the profile it ran");
    assert!(!restored, "a clean handoff comes back saved");
    renderer::config::clear_live_overlay_cache(&scratch.config());

    drop(sender);
    assert!(!scratch.sidecar().exists(), "no second handoff");
    drop(taken);
}

/// A clean host of the file's active profile hands nothing over and drops
/// the overlay it consumed at its start before it lets go of the port, so a
/// successor in the process reads the file (kept when the file fails to
/// parse: it is the last state that ran). Its later teardown does not drop
/// the overlay the successor consumed since.
#[test]
fn a_clean_host_of_the_files_profile_drops_its_overlay_before_it_lets_go() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for parse_error in [false, true] {
        let scratch = Scratch::new(&format!("clean-overlay-{parse_error}"));
        let config = scratch.config();
        let file = Config {
            render: Some(Default::default()),
            ..Default::default()
        };
        file.save(&config).unwrap();
        // The overlay this host consumed at its start.
        file.save_without_backup(&scratch.sidecar()).unwrap();
        let _ = Config::load_or_default_with_live(&config);
        assert!(renderer::config::live_overlay_active(&config));
        let (control, sender, port) = listener(&scratch);
        control.set_profiles_info(file.profiles_info());
        if parse_error {
            control.set_config_status(Some(
                renderer::config::ConfigLoadStatus::ParseError
                    .as_str()
                    .into(),
            ));
        }

        let taken = take_port(port, YIELD_REBIND_BUDGET).expect("the port is handed over");
        assert_eq!(
            renderer::config::live_overlay_active(&config),
            parse_error,
            "dropped before the port freed, parse error: {parse_error}"
        );
        assert!(!scratch.sidecar().exists(), "nothing handed over");

        // The successor consumes a handoff of its own.
        file.save_without_backup(&scratch.sidecar()).unwrap();
        let _ = Config::load_or_default_with_live(&config);
        assert!(renderer::config::live_overlay_active(&config));
        drop(sender);
        assert!(
            renderer::config::live_overlay_active(&config),
            "the old teardown keeps the successor's overlay, parse error: {parse_error}"
        );
        drop(taken);
    }
}

/// A second engine starts while another process holds the port and will not
/// yield: its bind fails, and it runs on without a listener. The port's
/// holder owns the live state, so this engine's teardown (its own state
/// unsaved, or another profile than the file's) leaves the holder's handoff
/// as it was. Once it does bind the port, what it accepts is handed over as
/// for any listener.
#[test]
fn a_sender_that_never_held_the_port_hands_nothing_over() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("never-bound");

    // The holder: another process's listener, which has handed its
    // unsaved state over to whatever takes the port next.
    let holder = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = holder.local_addr().unwrap().port();
    let (owner_control, owner, _) = listener(&scratch);
    edit_rear(&owner_control, 3.75);
    owner.write_live_handoff_sidecar();
    drop(owner);
    renderer::config::clear_live_overlay_cache(&scratch.config());
    assert_eq!(rear_in(&scratch.sidecar()), Some(3.75));

    let control = fixture_control();
    control.set_config_path(scratch.config());
    let mut sender = test_sender();
    sender.attach_renderer_control(Arc::clone(&control));
    sender.start_listener(port, false).unwrap();
    assert!(!sender.is_listening(), "the port is the holder's");
    edit_rear(&control, 1.0);
    drop(sender);
    assert_eq!(
        rear_in(&scratch.sidecar()),
        Some(3.75),
        "a sender that never held the port replaced its holder's handoff"
    );

    // Once the holder is gone and the sender binds, its listener's state is
    // handed over at its teardown.
    drop(holder);
    let mut sender = test_sender();
    sender.attach_renderer_control(Arc::clone(&control));
    sender.start_listener(port, false).unwrap();
    assert!(sender.is_listening(), "the port is free again");
    drop(sender);
    assert_eq!(rear_in(&scratch.sidecar()), Some(1.0));
}
