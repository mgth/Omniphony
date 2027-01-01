//! Commands through the running listener, before and after the renderer has
//! said what it is, one that announces nothing included.

use super::issued::Issued;
use super::*;
use crate::osc_contract as contract;

pub(super) const GAIN: &str = contract::CONTROL_REALTIME_MASTER_GAIN;
/// Long enough for a loaded machine; every wait ends as soon as it can.
pub(super) const PATIENCE: Duration = Duration::from_secs(20);

pub(super) fn message(addr: &str, args: Vec<OscType>) -> OscPacket {
    OscPacket::Message(OscMessage {
        addr: addr.into(),
        args,
    })
}

pub(super) fn text(addr: &str, value: String) -> OscPacket {
    message(addr, vec![OscType::String(value)])
}

pub(super) fn capabilities() -> OscPacket {
    text(contract::STATE_CAPABILITIES, "{}".into())
}

pub(super) fn gain_state(gain: f32) -> OscPacket {
    message(
        contract::STATE_REALTIME_MASTER_GAIN,
        vec![OscType::Float(gain), OscType::Int(0)],
    )
}

pub(super) fn complete() -> OscPacket {
    message(contract::STATE_SNAPSHOT_COMPLETE, vec![OscType::Int(1)])
}

/// The renderer's end of a session, and the Studio's.
pub(super) struct Bench {
    pub(super) renderer: UdpSocket,
    _tcp: socket2::Socket,
    /// Where the Studio listens.
    pub(super) studio: SocketAddr,
    pub(super) live: SharedLive,
    pub(super) stats: Arc<OscStats>,
    pub(super) tx: ControlTx,
    pub(super) worker: Worker,
    /// The datagrams sent to the Studio.
    pub(super) said: std::cell::Cell<u64>,
    /// The requests for the state that came, by their addresses.
    pub(super) asked: Vec<String>,
}

impl Bench {
    pub(super) fn new() -> Self {
        Self::started(false, |_| Arc::new(|| {}))
    }

    /// With what shows the model, which `waker` makes for it.
    pub(super) fn started(playout_sync: bool, waker: impl FnOnce(&SharedLive) -> Waker) -> Self {
        let (renderer, tcp) = test_ports::datagram_renderer();
        let live = Arc::new(Mutex::new(Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let stats = OscStats::new();
        let (port, tx, worker) = spawn_listener(
            live.clone(),
            waker(&live),
            stats.clone(),
            ListenerConfig {
                listen_port: 0,
                register: Some(renderer.local_addr().unwrap()),
                metering: false,
                playout_sync,
            },
        )
        .unwrap();
        Self {
            renderer,
            _tcp: tcp,
            studio: SocketAddr::from(([127, 0, 0, 1], port)),
            live,
            stats,
            tx,
            worker,
            said: Default::default(),
            asked: Vec::new(),
        }
    }

    /// One bundle of state to the Studio.
    pub(super) fn say(&self, content: Vec<OscPacket>) {
        let bundle = OscPacket::Bundle(OscBundle {
            timetag: OscTime {
                seconds: 0,
                fractional: 1,
            },
            content,
        });
        let bytes = encoder::encode(&bundle).unwrap();
        self.renderer.send_to(&bytes, self.studio).unwrap();
        self.said.set(self.said.get() + 1);
    }

    pub(super) fn until(&self, what: &str, holds: impl Fn(&Live) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !holds(&self.live.lock().unwrap()) {
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub(super) fn until_registered(&self, registered: bool) {
        let stats = &self.stats;
        self.until("registered, or not any more", |_| {
            stats.registered.load(Ordering::Relaxed) == registered
        });
    }

    pub(super) fn until_known(&self) {
        self.until("the renderer is known", |live| {
            live.said.issued() != Issued::Unknown
        });
    }

    pub(super) fn send(&self, addr: &str, args: Vec<OscType>) {
        self.tx
            .send(Control::Send {
                address: addr.to_owned().into(),
                args,
            })
            .unwrap();
    }

    /// A gain given as the panels do: shown at once, then sent.
    pub(super) fn set_gain(&self, gain: f32) {
        self.live.lock().unwrap().app.master_gain = Some(f64::from(gain));
        self.send(GAIN, vec![OscType::Float(gain), OscType::Int(1)]);
    }

    /// The next command that reaches the renderer; `None` once none came for
    /// `within`. The listener's own requests are counted, not returned.
    pub(super) fn next(&mut self, within: Duration) -> Option<OscPacket> {
        self.renderer
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let deadline = Instant::now() + within;
        let mut buf = vec![0; RECV_BUF];
        while Instant::now() < deadline {
            let Ok(n) = self.renderer.recv(&mut buf) else {
                continue;
            };
            let (_, packet) = decoder::decode_udp(&buf[..n]).unwrap();
            if let OscPacket::Message(m) = &packet {
                match m.addr.as_str() {
                    contract::REGISTER | contract::CONTROL_STATE_REFRESH => {
                        self.asked.push(m.addr.clone());
                        continue;
                    }
                    contract::HEARTBEAT | "/omniphony/control/metering" => continue,
                    _ => {}
                }
            }
            return Some(packet);
        }
        None
    }

    /// The listener has done all it had to with what it was given by now, the
    /// commands and the state: what is logged is logged, and no command came
    /// of it. By what it does, not by the time it takes: a registration alone
    /// can hold it for a while, where a refused connection is slow to be
    /// (Windows).
    pub(super) fn nothing_comes(&mut self, why: &str) {
        // The queue is in order, and so is the way here.
        let came = self.until_marker();
        assert!(came.is_none(), "{why}: {came:?}");
        // It asks for the state at the end of the turn that sent the marker.
        // That turn is over once it receives a datagram, and the next one
        // too, which may ask as well, once it receives another.
        for _ in 0..2 {
            self.say(Vec::new());
        }
        let deadline = Instant::now() + PATIENCE;
        while self.stats.packets.load(Ordering::Relaxed) < self.said.get() {
            assert!(Instant::now() < deadline, "the listener receives nothing");
            std::thread::sleep(Duration::from_millis(2));
        }
        let came = self.until_marker();
        assert!(came.is_none(), "{why}: {came:?}");
    }

    /// Give the one command that is always sent, and wait for it: the command
    /// that came before it, if any.
    fn until_marker(&mut self) -> Option<OscPacket> {
        let marker = text(contract::CONTROL_QUIT, "marker".into());
        let OscPacket::Message(quit) = marker.clone() else {
            unreachable!();
        };
        self.send(&quit.addr, quit.args);
        let came = self.next(PATIENCE).expect("the marker");
        (came != marker).then_some(came)
    }

    /// How many times the state was asked for by now.
    pub(super) fn asked_by_now(&mut self) -> usize {
        self.nothing_comes("only requests");
        self.asked.len()
    }

    /// Until the state has been asked for more than `before` times: how it
    /// was, that time.
    pub(super) fn asked_again(&mut self, before: usize, why: &str) -> &str {
        let deadline = Instant::now() + PATIENCE;
        while self.asked.len() <= before {
            assert!(Instant::now() < deadline, "not asked again: {why}");
            let came = self.next(Duration::from_millis(50));
            assert!(came.is_none(), "{came:?}");
        }
        &self.asked[before]
    }

    pub(super) fn shown_gain(&self) -> Option<f64> {
        self.live.lock().unwrap().app.master_gain
    }

    pub(super) fn log(&self) -> Vec<String> {
        let live = self.live.lock().unwrap();
        live.log.iter().map(|line| line.message.clone()).collect()
    }
}

pub(super) fn plain(packet: Option<OscPacket>) -> OscMessage {
    match packet {
        Some(OscPacket::Message(message)) => message,
        other => panic!("not a plain message: {other:?}"),
    }
}

/// A drag begun before the renderer has said what it is: none of it is sent,
/// the log has one line for it, and what is shown is then the renderer's,
/// though the gain it announced came before the drag.
#[test]
fn before_the_renderer_is_known_a_drag_is_not_sent_and_does_not_stay_shown() {
    // One that never announces itself is known by the end of its state only.
    for rest in [vec![capabilities(), complete()], vec![complete()]] {
        let mut bench = Bench::new();
        bench.say(vec![gain_state(0.5)]);
        bench.until("its gain", |live| live.app.master_gain == Some(0.5));
        for step in 0..50 {
            bench.set_gain(step as f32 / 100.0);
        }
        bench.nothing_comes("not known yet");
        assert_eq!(bench.log().len(), 1, "{:?}", bench.log());
        assert!(bench.log()[0].contains(GAIN));
        // The way out stays open.
        bench.send(contract::CONTROL_QUIT, Vec::new());
        assert_eq!(plain(bench.next(PATIENCE)).addr, contract::CONTROL_QUIT);

        let asked = bench.asked_by_now();
        bench.say(rest.clone());
        bench.until_known();
        assert_eq!(bench.shown_gain(), Some(f64::from(0.49f32)));
        // Without a count of its state, it knows no refresh.
        let how = bench.asked_again(asked, "the drag is shown and was not sent");
        assert_eq!(how, contract::REGISTER);
        bench.say(vec![gain_state(0.5), complete()]);
        bench.until("the renderer's gain", |live| {
            live.app.master_gain == Some(0.5)
        });
        bench.nothing_comes("nothing of the drag is sent late");
        assert_eq!(bench.log().len(), 1);

        // Lost again, though nothing was sent in between: another line.
        bench.say(vec![message(contract::HEARTBEAT_UNKNOWN, vec![])]);
        bench.until("lost", |live| live.said.issued() == Issued::Unknown);
        bench.set_gain(0.25);
        bench.nothing_comes("the renderer is lost");
        assert_eq!(bench.log().len(), 2, "{:?}", bench.log());
        bench.say(rest);
        bench.until_known();

        bench.set_gain(0.75);
        assert!(
            plain(bench.next(PATIENCE)).addr == GAIN,
            "what follows is sent"
        );
        assert_eq!(bench.log().len(), 2);
    }
}

/// Given on what was shown before the renderer's state, and still queued when
/// that came: not sent, and corrected at once, not with the next packet.
#[test]
fn a_command_given_before_the_renderer_was_known_is_not_sent_after() {
    let mut bench = Bench::new();
    bench.say(vec![capabilities(), gain_state(0.5), complete()]);
    bench.until_known();
    let asked = bench.asked_by_now();
    let control = Control::Send {
        address: GAIN.into(),
        args: vec![OscType::Float(0.25), OscType::Int(1)],
    };
    bench.tx.send_issued(Issued::Unknown, control);
    bench.asked_again(asked, "it was not sent");
    bench.nothing_comes("it was given to nobody");
}

/// The renderer went away: what answers next may be another one.
#[test]
fn after_a_renderer_is_lost_nothing_is_sent_until_the_next_is_known() {
    for lost in [
        message(contract::HEARTBEAT_UNKNOWN, vec![]),
        message(contract::STATE_SHUTDOWN, vec![]),
    ] {
        let mut bench = Bench::new();
        bench.say(vec![capabilities(), complete()]);
        bench.until_known();
        let asked = bench.asked_by_now();
        bench.say(vec![lost.clone()]);
        bench.until("not known any more", |live| {
            live.said.issued() == Issued::Unknown
        });
        bench.set_gain(0.25);
        bench.nothing_comes("whoever is there now");
        bench.asked_again(asked, "what is there now");
        bench.say(vec![capabilities(), complete()]);
        bench.until_known();
        bench.set_gain(0.25);
        assert_eq!(plain(bench.next(PATIENCE)).addr, GAIN);
    }
}

/// A layout imported, or an object muted, and not sent: the engine's own layout
/// is the one it sent before, and it names only the objects that are muted.
#[test]
fn a_layout_or_mute_that_is_not_sent_does_not_stay_shown() {
    let layout = |name: &str| {
        let speaker = r#"{"name":"L","az":-30.0,"el":0.0,"distance":1.0,"spatialize":true}"#;
        text(
            contract::STATE_LAYOUT,
            format!(r#"{{"name":"{name}","speakers":[{speaker}]}}"#),
        )
    };
    let mut bench = Bench::new();
    let muted = message("/omniphony/state/object/3/mute", vec![OscType::Int(1)]);
    let state = [capabilities(), layout("its own"), muted, complete()];
    bench.say(state.to_vec());
    bench.until_known();
    bench.say(vec![message(contract::HEARTBEAT_UNKNOWN, vec![])]);
    bench.until("lost", |live| live.said.issued() == Issued::Unknown);
    let asked = bench.asked_by_now();
    {
        let mut live = bench.live.lock().unwrap();
        let mut imported = live.app.layouts[0].clone();
        imported.name = "imported".into();
        live.app.layouts = vec![imported];
        live.app.object_mutes.insert("4".into(), 1);
        let own = crate::host::services::object_test::SOURCE_ID;
        live.app.object_mutes.insert(own.into(), 1);
    }
    bench.send("/omniphony/control/object/4/mute", vec![OscType::Int(1)]);
    bench.until("not sent", |live| !live.log.is_empty());
    // Every request is answered, the one for the loss first: its answer may
    // have left before the edit.
    let own = crate::host::services::object_test::SOURCE_ID;
    let corrected = |live: &Live| {
        let mutes = &live.app.object_mutes;
        let muted = mutes.len() == 2 && mutes.contains_key("3") && mutes.contains_key(own);
        live.app.layouts[0].name == "its own" && muted
    };
    let deadline = Instant::now() + PATIENCE;
    let mut answered = asked;
    while !corrected(&bench.live.lock().unwrap()) {
        assert!(Instant::now() < deadline, "what was not sent stays shown");
        bench.next(Duration::from_millis(20));
        if bench.asked.len() > answered {
            answered = bench.asked.len();
            bench.say(state.to_vec());
        }
    }
}

/// Sent, but after the link was lost and before that was noticed: nothing says
/// it did not arrive, and the renderer's next state corrects it all the same.
#[test]
fn what_was_sent_into_a_lost_link_does_not_stay_shown() {
    let mut bench = Bench::new();
    bench.say(vec![capabilities(), complete()]);
    bench.until_known();
    let muted = |live: &Live| live.app.object_mutes.contains_key("4");
    bench
        .live
        .lock()
        .unwrap()
        .app
        .object_mutes
        .insert("4".into(), 1);
    bench.send("/omniphony/control/object/4/mute", vec![OscType::Int(1)]);
    plain(bench.next(PATIENCE));
    assert!(muted(&bench.live.lock().unwrap()));
    bench.say(vec![message(contract::HEARTBEAT_UNKNOWN, vec![])]);
    bench.until("lost", |live| live.said.issued() == Issued::Unknown);
    bench.say(vec![capabilities(), complete()]);
    bench.until_known();
    assert!(!muted(&bench.live.lock().unwrap()));
    assert!(bench.log().iter().all(|line| !line.contains("not sent")));
}

/// Two marks the renderer's state does not carry: a recompute to come, and a
/// bridge list that waits for a restart. Neither is to come of an edit that
/// was not sent, or was sent as the link was being lost.
#[test]
fn an_edit_that_went_nowhere_is_not_waited_for() {
    use crate::host::commands::{bridges, render};
    for lost_first in [true, false] {
        let mut bench = Bench::new();
        bench.say(vec![capabilities(), complete()]);
        bench.until_known();
        let mut state = crate::host::commands::tests::state();
        state.inner = bench.live.clone();
        state.osc_tx = bench.tx.clone();
        let edit = || {
            render::mark_recompute_pending(&state);
            bridges::set_render_bridge_paths(&state, vec!["/a.so".into()]);
        };
        let waits = |live: &Live| {
            live.recompute_deadline.is_some()
                || live.recompute_timed_out
                || live.app.vbap_recomputing == Some(true)
        };
        if !lost_first {
            edit();
            plain(bench.next(PATIENCE));
            let live = bench.live.lock().unwrap();
            assert!(waits(&live) && live.app.render_bridges_edited);
        }
        bench.say(vec![message(contract::HEARTBEAT_UNKNOWN, vec![])]);
        bench.until("lost", |live| live.said.issued() == Issued::Unknown);
        if lost_first {
            edit();
        }
        // At once, not when the renderer is back.
        bench.until("nothing is awaited", |live| !waits(live));
        let asked = bench.asked_by_now();
        bench.say(vec![capabilities(), complete()]);
        bench.until_known();
        if lost_first {
            bench.asked_again(asked, "the edit was not sent");
        }
        bench.until("no restart is due", |live| !live.app.render_bridges_edited);
    }
}

/// A stop still queued when the renderer was lost, and one sent before the
/// loss was noticed: the renderer plays on, so each is given again.
#[test]
fn a_stop_that_went_nowhere_is_given_again() {
    use crate::host::commands::gain;
    use crate::host::services::test_stops;
    let mut bench = Bench::new();
    bench.say(vec![capabilities(), complete()]);
    bench.until_known();
    let mut state = crate::host::commands::tests::state();
    state.inner = bench.live.clone();
    state.osc_tx = bench.tx.clone();
    let args = vec![OscType::Int(-1)];
    let address = contract::CONTROL_SPEAKER_TEST;
    gain::control_speaker_test(&state, -1, 0.0, "test_only".into());
    plain(bench.next(PATIENCE));
    test_stops::tick(&state, Instant::now());
    bench.nothing_comes("it was sent");

    let address = address.into();
    let queued = Control::Send { address, args };
    bench.tx.send_issued(Issued::Unknown, queued);
    bench.until("not sent", |live| !live.log.is_empty());
    test_stops::tick(&state, Instant::now());
    assert_eq!(
        plain(bench.next(PATIENCE)).addr,
        contract::CONTROL_SPEAKER_TEST
    );

    bench.say(vec![message(contract::HEARTBEAT_UNKNOWN, vec![])]);
    bench.until("lost", |live| live.said.issued() == Issued::Unknown);
    bench.say(vec![capabilities(), complete()]);
    bench.until_known();
    test_stops::tick(&state, Instant::now());
    assert_eq!(
        plain(bench.next(PATIENCE)).addr,
        contract::CONTROL_SPEAKER_TEST
    );
}

/// A stop given while the renderer is lost waits for it through a
/// reconnection to the same address: the test plays on there. Elsewhere, there
/// is none of ours.
#[test]
fn a_stop_waits_through_a_reconnection() {
    use crate::host::commands::gain;
    use crate::host::services::test_stops;
    for elsewhere in [false, true] {
        let mut bench = Bench::new();
        bench.say(vec![capabilities(), complete()]);
        bench.until_known();
        let mut state = crate::host::commands::tests::state();
        state.inner = bench.live.clone();
        state.osc_tx = bench.tx.clone();
        bench.say(vec![message(contract::HEARTBEAT_UNKNOWN, vec![])]);
        bench.until("lost", |live| live.said.issued() == Issued::Unknown);
        gain::control_speaker_test(&state, -1, 0.0, "test_only".into());
        bench.nothing_comes("the engine is lost");
        let (other, _tcp) = test_ports::datagram_renderer();
        let here = bench.renderer.local_addr().unwrap();
        let target = if elsewhere {
            other.local_addr().unwrap()
        } else {
            here
        };
        let before = bench.live.lock().unwrap().snapshot_epoch;
        bench
            .tx
            .send(Control::Reconnect { target, request: 1 })
            .unwrap();
        bench.until("reset", |live| live.snapshot_epoch != before);
        if elsewhere {
            bench.renderer = other;
        }
        bench.say(vec![capabilities(), complete()]);
        bench.until_known();
        test_stops::tick(&state, Instant::now());
        if elsewhere {
            bench.nothing_comes("another engine");
        } else {
            let stop = plain(bench.next(PATIENCE));
            assert_eq!(stop.addr, contract::CONTROL_SPEAKER_TEST);
        }
    }
}

/// A message of an upload that is not sent ends its attempt, as a link lost
/// does, and the uploader begins again.
#[test]
fn an_upload_message_that_is_not_sent_ends_the_attempt() {
    let mut bench = Bench::new();
    let begin = |bench: &Bench| {
        let transfer = bench.stats.upload_link.begin();
        bench
            .tx
            .send(Control::SendUpload {
                transfer,
                first: true,
                address: contract::CONTROL_FILE_UPLOAD_BEGIN,
                args: Vec::new(),
                bytes: 0,
            })
            .unwrap();
        bench.stats.upload_link.settled(transfer, 1, PATIENCE)
    };
    assert_eq!(begin(&bench), UploadFate::LinkLost);
    assert!(bench.log().is_empty(), "the uploader says it");
    bench.say(vec![capabilities(), complete()]);
    bench.until_known();
    assert_eq!(begin(&bench), UploadFate::Delivered);
    let begun = plain(bench.next(PATIENCE));
    assert_eq!(begun.addr, contract::CONTROL_FILE_UPLOAD_BEGIN);
}
