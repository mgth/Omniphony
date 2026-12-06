//! What leaves the listener's socket for a command, by what it was issued
//! under (`guard`): the invariant's ways to break, one test each, against a
//! renderer played over UDP.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rosc::{OscMessage, OscPacket, OscType, decoder, encoder};

use super::dispatch::Live;
use super::guard::tests::{A, as_bundle, well_formed};
use super::*;
use crate::osc_contract as c;

/// The renderer's side: a socket the Studio registers with.
struct Renderer {
    udp: UdpSocket,
}

impl Renderer {
    fn new() -> Self {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        Self { udp }
    }

    fn addr(&self) -> SocketAddr {
        self.udp.local_addr().unwrap()
    }

    /// The next packet that is not the session's own (register, heartbeat,
    /// the metering choice), within two seconds.
    fn next(&self) -> Option<OscPacket> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut buf = vec![0u8; 65_536];
        while Instant::now() < deadline {
            let Ok((n, _)) = self.udp.recv_from(&mut buf) else {
                continue;
            };
            let (rest, packet) = decoder::decode_udp(&buf[..n]).unwrap();
            assert!(rest.is_empty());
            match &packet {
                OscPacket::Message(m)
                    if [c::REGISTER, c::HEARTBEAT, c::CONTROL_METERING]
                        .contains(&m.addr.as_str()) => {}
                _ => return Some(packet),
            }
        }
        None
    }

    /// Nothing of what was queued before was sent here: the next thing to
    /// arrive is the state refresh queued now, which the listener sends
    /// plain, in its turn, whatever the stamps. (Not a wait: a listener
    /// that is slow does not make this pass.)
    fn heard_nothing(&self, studio: &Studio) -> bool {
        studio.tx.send(Control::RefreshState).unwrap();
        matches!(self.next(), Some(OscPacket::Message(m)) if m.addr == c::CONTROL_STATE_REFRESH)
    }

    /// Nothing but the session's own arrives for a while: for a renderer
    /// the Studio has left, which a refresh would not reach.
    fn stays_silent(&self) -> bool {
        let deadline = Instant::now() + Duration::from_millis(400);
        let mut buf = vec![0u8; 65_536];
        while Instant::now() < deadline {
            if let Ok((n, _)) = self.udp.recv_from(&mut buf) {
                match decoder::decode_udp(&buf[..n]).unwrap().1 {
                    OscPacket::Message(m)
                        if [c::REGISTER, c::HEARTBEAT, c::CONTROL_METERING]
                            .contains(&m.addr.as_str()) => {}
                    _ => return false,
                }
            }
        }
        true
    }

    fn say(&self, studio: u16, addr: &str, args: Vec<OscType>) {
        let bytes = encoder::encode(&OscPacket::Message(OscMessage {
            addr: addr.into(),
            args,
        }))
        .unwrap();
        self.udp.send_to(&bytes, ("127.0.0.1", studio)).unwrap();
    }

    /// Say what a renderer of `revision` says of itself, with the pair of
    /// `owner` in its profiles when it has one.
    fn describe(&self, studio: u16, revision: u32, owner: Option<Owner>) {
        self.say(
            studio,
            c::STATE_CAPABILITIES,
            vec![OscType::String(format!(
                r#"{{"contractRevision":{revision}}}"#
            ))],
        );
        self.announce(studio, owner);
    }

    fn announce(&self, studio: u16, owner: Option<Owner>) {
        let pair = owner.map_or(String::new(), |owner| {
            format!(
                r#","generation":{},"instance_epoch":{}"#,
                owner.profile_generation as u32, owner.instance_epoch
            )
        });
        self.say(
            studio,
            c::STATE_PROFILES,
            vec![OscType::String(format!(
                r#"{{"active":"a","names":["a","b"]{pair}}}"#
            ))],
        );
    }
}

struct Studio {
    stats: Arc<OscStats>,
    tx: ControlTx,
    worker: Worker,
    live: SharedLive,
    port: u16,
}

fn studio(renderer: &Renderer) -> Studio {
    let stats = OscStats::new();
    let live: SharedLive = Arc::new(Mutex::new(Live::new(
        crate::model::app_state::AppState::new(Vec::new()),
    )));
    let (port, tx, worker) = spawn_listener(
        live.clone(),
        Arc::new(|| {}),
        stats.clone(),
        ListenerConfig {
            listen_port: 0,
            register: Some(renderer.addr()),
            metering: false,
            playout_sync: false,
        },
    )
    .unwrap();
    Studio {
        stats,
        tx,
        worker,
        live,
        port,
    }
}

impl Studio {
    fn issued_becomes(&self, issued: Issued) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.stats.issue.get() != issued {
            assert!(
                Instant::now() < deadline,
                "issued under {:?}, not {issued:?}",
                self.stats.issue.get()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn edit(value: f32) -> Control {
    Control::Send {
        address: c::CONTROL_ROOM_RATIO_REAR.into(),
        args: vec![OscType::Float(value)],
    }
}

fn b() -> Owner {
    Owner {
        instance_epoch: A.instance_epoch,
        profile_generation: A.profile_generation + 1,
    }
}

/// A command issued while profile generation A was shown, and sent after
/// the renderer announced B, leaves as a bundle guarded for A, never as a
/// plain message: the renderer refuses it. One issued after is for B. The
/// refusal is said and the renderer's state asked again.
#[test]
fn a_command_carries_the_owner_it_was_issued_under_past_a_profile_change() {
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    renderer.describe(studio.port, 12, Some(A));
    studio.issued_becomes(Issued::Guarded(A));

    // Issued under A, and still on its way when B is announced: a second
    // queue with the listener's stamp stands for the wait.
    let (late_tx, late_rx) = control_channel(studio.stats.issue.clone());
    late_tx.send(edit(1.0)).unwrap();
    renderer.announce(studio.port, Some(b()));
    studio.issued_becomes(Issued::Guarded(b()));
    let late = late_rx.try_recv_queued().unwrap();
    assert_eq!(late.issued, Issued::Guarded(A));
    studio.tx.send_as(late.issued, late.control).unwrap();
    studio.tx.send(edit(2.0)).unwrap();

    let first = renderer.next().expect("the command issued under A");
    let (owner, addresses) = well_formed(as_bundle(&first));
    assert_eq!(owner, A, "guarded for the owner of its issue");
    assert_eq!(addresses, [c::CONTROL_ROOM_RATIO_REAR]);
    let second = renderer.next().expect("the command issued under B");
    assert_eq!(well_formed(as_bundle(&second)).0, b());

    // The renderer refuses the first: said, and its state is asked again.
    renderer.say(
        studio.port,
        c::STATE_CONTROL_ERROR,
        vec![
            OscType::String("/omniphony/control/guard".into()),
            OscType::String("stale_destination".into()),
            OscType::String("not applied".into()),
        ],
    );
    match renderer.next() {
        Some(OscPacket::Message(m)) => assert_eq!(m.addr, c::CONTROL_STATE_REFRESH),
        other => panic!("the state is asked again, plain: {other:?}"),
    }
    assert!(
        studio
            .live
            .lock()
            .unwrap()
            .log
            .iter()
            .any(|line| line.message.contains("Edit not applied")),
        "the refusal is said"
    );
    studio.worker.shutdown();
}

/// A renderer older than revision 12 applies nothing from a bundle: it is
/// sent plain messages, a group as its messages in order.
#[test]
fn below_revision_12_commands_leave_plain() {
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    renderer.describe(studio.port, 11, None);
    studio.issued_becomes(Issued::Plain { session: 0 });
    studio.tx.send(edit(1.0)).unwrap();
    studio.tx.grouped(|| {
        studio.tx.send(edit(2.0)).unwrap();
        studio.tx.send(edit(3.0)).unwrap();
    });
    for value in [1.0, 2.0, 3.0] {
        match renderer.next() {
            Some(OscPacket::Message(m)) => {
                assert_eq!(m.addr, c::CONTROL_ROOM_RATIO_REAR);
                assert_eq!(m.args, [OscType::Float(value)]);
            }
            other => panic!("a plain message: {other:?}"),
        }
    }
    studio.worker.shutdown();
}

/// A command queued behind a reconnection was issued for the renderer of
/// before: the listener gives it up with the reconnection, and the new
/// renderer gets nothing of it, before or after it said what it speaks.
/// One that reaches the queue after the reconnection with the stamp of
/// before (the next part of a transfer, from a thread that waits for no
/// frame) still carries the owner of its issue: a renderer that checks
/// guards gets it guarded for the renderer of before, and refuses it; an
/// older one does not get it. The old renderer gets nothing.
#[test]
fn a_command_queued_behind_a_reconnection_carries_the_owner_of_its_issue() {
    for revision in [12, 11] {
        let old = Renderer::new();
        let new = Renderer::new();
        let mut studio = studio(&old);
        old.describe(studio.port, 12, Some(A));
        studio.issued_becomes(Issued::Guarded(A));
        {
            // As a frame does: the listener applies nothing, the
            // reconnection included, until the frame's commands are queued.
            let _frame = studio.stats.apply_gate.lock();
            studio
                .tx
                .send(Control::Reconnect {
                    request: 1,
                    target: new.addr(),
                })
                .unwrap();
            studio.tx.send(edit(1.0)).unwrap();
        }
        // The model was made anew: nothing is shown, nothing is known.
        studio.issued_becomes(Issued::Unknown { session: 1 });
        // Issued before, queued after: once the listener is done with the
        // reconnection, which it applies under the gate.
        drop(studio.stats.apply_gate.lock());
        studio.tx.send_as(Issued::Guarded(A), edit(2.0)).unwrap();
        assert!(
            new.heard_nothing(&studio),
            "not before the new renderer said what it speaks"
        );
        if revision >= 12 {
            new.describe(studio.port, 12, Some(b()));
            let sent = new.next().expect("the late command, at the new renderer");
            let bundle = as_bundle(&sent);
            let (owner, addresses) = well_formed(bundle);
            assert_eq!(owner, A, "the owner of its issue, not the new renderer's");
            assert_eq!(addresses, [c::CONTROL_ROOM_RATIO_REAR]);
            assert_eq!(
                bundle.content[1],
                OscPacket::Message(OscMessage {
                    addr: c::CONTROL_ROOM_RATIO_REAR.into(),
                    args: vec![OscType::Float(2.0)],
                }),
                "the one queued behind the reconnection was given up"
            );
            studio.issued_becomes(Issued::Guarded(b()));
        } else {
            new.describe(studio.port, 11, None);
            studio.issued_becomes(Issued::Plain { session: 1 });
        }
        assert!(
            new.heard_nothing(&studio),
            "nothing else, revision {revision}"
        );
        assert!(old.stays_silent());
        studio.worker.shutdown();
    }
}

fn quit() -> Control {
    Control::Send {
        address: c::CONTROL_QUIT.into(),
        args: vec![],
    }
}

/// The next thing the renderer gets is a quit, as a plain message.
fn gets_a_plain_quit(renderer: &Renderer, when: &str) {
    match renderer.next() {
        Some(OscPacket::Message(m)) => {
            assert_eq!(m.addr, c::CONTROL_QUIT, "{when}");
            assert!(m.args.is_empty(), "{when}");
        }
        other => panic!("a plain quit, {when}: {other:?}"),
    }
}

/// A quit is for the renderer connected to, whatever it is: it leaves at
/// once and plain while that renderer has said nothing of itself, where
/// any other command waits.
#[test]
fn a_quit_leaves_at_once_to_a_renderer_that_has_said_nothing() {
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    assert!(!studio.stats.issue.now().2, "nothing said yet");
    studio.tx.send(quit()).unwrap();
    gets_a_plain_quit(&renderer, "before the renderer said what it is");
    assert!(renderer.heard_nothing(&studio), "once");
    studio.worker.shutdown();
}

/// A quit is a plain message to an older renderer and to one that checks
/// guards alike: never a bundle. No stamp decides it: one that names
/// another owner, another kind of engine or another connection, which
/// holds back any other command, leaves a quit as it is.
#[test]
fn a_quit_is_plain_to_any_renderer_whatever_its_stamp() {
    for revision in [11, 12] {
        let renderer = Renderer::new();
        let mut studio = studio(&renderer);
        let shown = if revision >= 12 {
            renderer.describe(studio.port, 12, Some(A));
            Issued::Guarded(A)
        } else {
            renderer.describe(studio.port, 11, None);
            Issued::Plain { session: 0 }
        };
        studio.issued_becomes(shown);
        studio.tx.send(quit()).unwrap();
        gets_a_plain_quit(&renderer, &format!("as issued now, revision {revision}"));
        for stamp in [
            Issued::Guarded(A),
            Issued::Guarded(Owner {
                instance_epoch: A.instance_epoch + 1,
                profile_generation: 0,
            }),
            Issued::Plain { session: 0 },
            Issued::Plain { session: 7 },
            Issued::Unknown { session: 0 },
            Issued::Unknown { session: 7 },
        ] {
            studio.tx.send_as(stamp, quit()).unwrap();
            gets_a_plain_quit(&renderer, &format!("{stamp:?}, revision {revision}"));
        }
        assert!(renderer.heard_nothing(&studio));
        studio.worker.shutdown();
    }
}

/// A quit queued behind a reconnection is sent at once to the renderer
/// connected to, plain, before that renderer has said anything: the exit
/// paths count on it within their grace period. The command queued with
/// it is given up, and the renderer of before gets neither.
#[test]
fn a_quit_queued_behind_a_reconnection_goes_to_the_new_renderer_at_once() {
    let old = Renderer::new();
    let new = Renderer::new();
    let mut studio = studio(&old);
    old.describe(studio.port, 12, Some(A));
    studio.issued_becomes(Issued::Guarded(A));
    {
        let _frame = studio.stats.apply_gate.lock();
        studio
            .tx
            .send(Control::Reconnect {
                request: 1,
                target: new.addr(),
            })
            .unwrap();
        studio.tx.send(edit(1.0)).unwrap();
        studio.tx.send(quit()).unwrap();
    }
    gets_a_plain_quit(&new, "with nothing said by the new renderer");
    assert!(!studio.stats.issue.now().2, "it has said nothing");
    assert!(new.heard_nothing(&studio), "the edit of before is not sent");
    assert!(old.stays_silent());
    studio.worker.shutdown();
}

/// Behind two reconnections a quit goes to the last renderer, once; one
/// queued between the two goes to the renderer connected to in its turn.
#[test]
fn a_quit_queued_behind_two_reconnections_goes_to_the_last_renderer() {
    for between in [false, true] {
        let old = Renderer::new();
        let middle = Renderer::new();
        let last = Renderer::new();
        let mut studio = studio(&old);
        old.describe(studio.port, 12, Some(A));
        studio.issued_becomes(Issued::Guarded(A));
        {
            let _frame = studio.stats.apply_gate.lock();
            studio
                .tx
                .send(Control::Reconnect {
                    request: 1,
                    target: middle.addr(),
                })
                .unwrap();
            if between {
                studio.tx.send(quit()).unwrap();
            }
            studio
                .tx
                .send(Control::Reconnect {
                    request: 2,
                    target: last.addr(),
                })
                .unwrap();
            if !between {
                studio.tx.send(quit()).unwrap();
            }
        }
        if between {
            gets_a_plain_quit(&middle, "queued while connecting to it");
            assert!(last.heard_nothing(&studio), "not sent twice");
        } else {
            gets_a_plain_quit(&last, "behind both");
            assert!(last.heard_nothing(&studio), "once");
            assert!(middle.stays_silent());
        }
        assert!(old.stays_silent());
        studio.worker.shutdown();
    }
}

/// A quit does not wait behind what the listener holds: it leaves at
/// once, and what was held still waits, in order, for the renderer to say
/// what it is.
#[test]
fn a_quit_leaves_ahead_of_what_the_listener_holds() {
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    studio.tx.send(edit(1.0)).unwrap();
    studio.tx.send(edit(2.0)).unwrap();
    assert!(renderer.heard_nothing(&studio), "held");
    studio.tx.send(quit()).unwrap();
    gets_a_plain_quit(&renderer, "while two commands are held");
    assert!(renderer.heard_nothing(&studio), "still held");
    renderer.describe(studio.port, 12, Some(A));
    for value in [1.0, 2.0] {
        let sent = renderer.next().expect("what was held");
        let bundle = as_bundle(&sent);
        assert_eq!(well_formed(bundle).0, A);
        assert_eq!(
            bundle.content[1],
            OscPacket::Message(OscMessage {
                addr: c::CONTROL_ROOM_RATIO_REAR.into(),
                args: vec![OscType::Float(value)],
            })
        );
    }
    studio.worker.shutdown();
}

/// With as many commands held as may be, a quit still leaves at once, and
/// takes the place of none of them: all are sent once the renderer has
/// said what it is.
#[test]
fn a_quit_leaves_when_the_listener_holds_all_it_may() {
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    for value in 0..HELD_MAX {
        studio.tx.send(edit(value as f32)).unwrap();
    }
    assert!(renderer.heard_nothing(&studio), "held");
    studio.tx.send(quit()).unwrap();
    gets_a_plain_quit(&renderer, "with the held queue full");
    renderer.describe(studio.port, 11, None);
    // The oldest was not given up for it: it is the first to arrive. (The
    // rest leave in one burst, which a socket's buffer may not all hold:
    // they are only checked to come in order.)
    let mut last = None;
    while let Some(packet) = renderer.next() {
        let OscPacket::Message(m) = packet else {
            panic!("a held command, plain");
        };
        assert_eq!(m.addr, c::CONTROL_ROOM_RATIO_REAR);
        let [OscType::Float(value)] = m.args[..] else {
            panic!("a held command's value");
        };
        match last {
            None => assert_eq!(value, 0.0, "the oldest held was given up"),
            Some(before) => assert!(value > before, "in order"),
        }
        last = Some(value);
        if value == (HELD_MAX - 1) as f32 {
            break;
        }
    }
    assert!(
        last.is_some_and(|value| value > 0.0),
        "the held commands left"
    );
    studio.worker.shutdown();
}

/// A quit issued during a frame leaves during the frame: it waits for no
/// gate, as any command. One sent inside a group is not of the group: the
/// group's commands so far leave first, in one bundle, then the quit
/// plain, then the rest.
#[test]
fn a_quit_leaves_during_a_frame_and_out_of_its_group() {
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    renderer.describe(studio.port, 12, Some(A));
    studio.issued_becomes(Issued::Guarded(A));
    studio.stats.apply_gate.hold_frame();
    studio.tx.send(quit()).unwrap();
    gets_a_plain_quit(&renderer, "while a frame holds the gate");
    studio.tx.grouped(|| {
        studio.tx.send(edit(1.0)).unwrap();
        studio.tx.send(edit(2.0)).unwrap();
        studio.tx.send(quit()).unwrap();
        studio.tx.send(edit(3.0)).unwrap();
    });
    let first = renderer.next().expect("the group so far");
    assert_eq!(
        well_formed(as_bundle(&first)),
        (
            A,
            vec![
                c::CONTROL_ROOM_RATIO_REAR.to_owned(),
                c::CONTROL_ROOM_RATIO_REAR.to_owned()
            ]
        )
    );
    gets_a_plain_quit(&renderer, "out of its group");
    let rest = renderer.next().expect("the rest of the group");
    assert_eq!(well_formed(as_bundle(&rest)).1.len(), 1);
    studio.stats.apply_gate.release_frame();
    studio.worker.shutdown();
}

/// What `finish_session_operations` queues before a reconnection: the
/// speaker test's stop, the object test off, the upload given up.
fn partings() -> [(&'static str, Vec<OscType>); 3] {
    [
        (
            c::CONTROL_SPEAKER_TEST,
            vec![
                OscType::Int(-1),
                OscType::Float(0.0),
                OscType::String("test_only".into()),
            ],
        ),
        (
            c::CONTROL_OBJECT_TEST,
            vec![OscType::Int(0), OscType::Float(0.5)],
        ),
        (c::CONTROL_BINAURAL_HRTF_UPLOAD_END, vec![OscType::Int(-1)]),
    ]
}

/// What ends an operation on the renderer being left reaches it, plain,
/// ahead of the reconnection: each of the three commands, whether that
/// renderer checks guards, is older, or has said nothing of itself (where
/// any other command is held, and then never sent to it). The renderer
/// connected to next gets none of them.
#[test]
fn what_ends_an_operation_reaches_the_renderer_being_left() {
    for (address, args) in partings() {
        for said in [Some(12), Some(11), None] {
            let old = Renderer::new();
            let new = Renderer::new();
            let mut studio = studio(&old);
            match said {
                Some(12) => {
                    old.describe(studio.port, 12, Some(A));
                    studio.issued_becomes(Issued::Guarded(A));
                }
                Some(revision) => {
                    old.describe(studio.port, revision, None);
                    studio.issued_becomes(Issued::Plain { session: 0 });
                }
                None => {}
            }
            {
                let _frame = studio.stats.apply_gate.lock();
                studio.tx.send(edit(1.0)).unwrap();
                studio.tx.parting(|| {
                    studio
                        .tx
                        .send(Control::Send {
                            address: address.into(),
                            args: args.clone(),
                        })
                        .unwrap();
                });
                studio
                    .tx
                    .send(Control::Reconnect {
                        request: 1,
                        target: new.addr(),
                    })
                    .unwrap();
            }
            let mut got = Vec::new();
            while got.len() < if said.is_some() { 2 } else { 1 } {
                got.push(old.next().expect("what was for the renderer being left"));
            }
            let parting = got.pop().unwrap();
            assert_eq!(
                parting,
                OscPacket::Message(OscMessage {
                    addr: address.into(),
                    args: args.clone(),
                }),
                "plain, {address}, said {said:?}"
            );
            assert!(new.heard_nothing(&studio), "{address}, said {said:?}");
            assert!(old.stays_silent(), "once, {address}, said {said:?}");
            studio.worker.shutdown();
        }
    }
}

/// What ends a test because the application is going away reaches the
/// renderer, plain, as the listener is shut down right after: the speaker
/// test's stop and the object test off, to a renderer that checks guards
/// and to one that has said nothing of itself (where any other command is
/// held, and lost with the application).
#[test]
fn what_ends_a_test_at_exit_reaches_the_renderer() {
    for (address, args) in &partings()[..2] {
        for said in [Some(12), None] {
            let renderer = Renderer::new();
            let mut studio = studio(&renderer);
            if said.is_some() {
                renderer.describe(studio.port, 12, Some(A));
                studio.issued_becomes(Issued::Guarded(A));
            }
            studio.tx.parting(|| {
                studio
                    .tx
                    .send(Control::Send {
                        address: (*address).into(),
                        args: args.clone(),
                    })
                    .unwrap();
            });
            studio.worker.shutdown();
            assert_eq!(
                renderer.next(),
                Some(OscPacket::Message(OscMessage {
                    addr: (*address).into(),
                    args: args.clone(),
                })),
                "plain, {address}, said {said:?}"
            );
        }
    }
}

/// Another renderer came back on the same address while an object test
/// was playing: the listener itself tells it to end the test it may have
/// been told to move. A stop, so a parting command: plain, at once, to a
/// renderer that has said nothing of itself yet.
#[test]
fn the_object_test_off_to_a_renderer_come_back_is_plain_and_not_held() {
    // Another instance is shown by an acknowledgement, or by its profiles
    // before any acknowledgement.
    for by_profiles in [false, true] {
        let renderer = Renderer::new();
        let mut studio = studio(&renderer);
        renderer.say(
            studio.port,
            c::HEARTBEAT_ACK,
            vec![OscType::Int(7), OscType::Int(0)],
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while studio.live.lock().unwrap().app.producer_epoch != Some(7) {
            assert!(Instant::now() < deadline, "the first renderer is known");
            std::thread::sleep(Duration::from_millis(2));
        }
        let told = vec![
            OscType::Int(1),
            OscType::Float(0.5),
            OscType::String("solo".into()),
        ];
        studio.live.lock().unwrap().object_test_on = Some(told.clone());
        if by_profiles {
            renderer.announce(
                studio.port,
                Some(Owner {
                    instance_epoch: 8,
                    profile_generation: 0,
                }),
            );
        } else {
            renderer.say(
                studio.port,
                c::HEARTBEAT_ACK,
                vec![OscType::Int(8), OscType::Int(0)],
            );
        }
        let mut off = told;
        off[0] = OscType::Int(0);
        assert_eq!(
            renderer.next(),
            Some(OscPacket::Message(OscMessage {
                addr: c::CONTROL_OBJECT_TEST.into(),
                args: off,
            })),
            "plain, with what the test was last told, and off (by profiles: {by_profiles})"
        );
        assert!(renderer.heard_nothing(&studio), "once");
        studio.worker.shutdown();
    }
}

/// What the listener still holds for the renderer being left does not
/// follow the stop that ends it: a start held since that renderer stopped
/// answering would otherwise be sent, guarded for the same owner, after
/// its stop, to the same renderer come back, with nothing left to stop
/// it. A parting command gives up what is held.
#[test]
fn what_is_held_does_not_follow_a_parting_command() {
    let old = Renderer::new();
    let new = Renderer::new();
    let mut studio = studio(&old);
    // Issued for A, and held: what answers has said nothing (as after a
    // registration that ended).
    studio.tx.send_as(Issued::Guarded(A), edit(1.0)).unwrap();
    assert!(old.heard_nothing(&studio), "held");
    let (address, args) = partings()[0].clone();
    {
        let _frame = studio.stats.apply_gate.lock();
        studio.tx.parting(|| {
            studio
                .tx
                .send(Control::Send {
                    address: address.into(),
                    args: args.clone(),
                })
                .unwrap();
        });
        studio
            .tx
            .send(Control::Reconnect {
                request: 1,
                target: new.addr(),
            })
            .unwrap();
    }
    match old.next() {
        Some(OscPacket::Message(m)) => assert_eq!(m.addr, address),
        other => panic!("the stop, plain: {other:?}"),
    }
    // The same instance and profile state, come back.
    new.describe(studio.port, 12, Some(A));
    studio.issued_becomes(Issued::Guarded(A));
    assert!(new.heard_nothing(&studio), "what was held was given up");
    assert!(old.stays_silent());
    studio.worker.shutdown();
}

/// A parting command is for the renderer it was queued for only: behind a
/// reconnection it is given up with the rest, and the new renderer does
/// not get it (a quit would).
#[test]
fn a_parting_command_behind_a_reconnection_is_not_sent() {
    for (address, args) in partings() {
        let old = Renderer::new();
        let new = Renderer::new();
        let mut studio = studio(&old);
        old.describe(studio.port, 12, Some(A));
        studio.issued_becomes(Issued::Guarded(A));
        {
            let _frame = studio.stats.apply_gate.lock();
            studio
                .tx
                .send(Control::Reconnect {
                    request: 1,
                    target: new.addr(),
                })
                .unwrap();
            studio.tx.parting(|| {
                studio
                    .tx
                    .send(Control::Send {
                        address: address.into(),
                        args: args.clone(),
                    })
                    .unwrap();
            });
        }
        studio.issued_becomes(Issued::Unknown { session: 1 });
        assert!(new.heard_nothing(&studio), "{address}");
        new.describe(studio.port, 11, None);
        studio.issued_becomes(Issued::Plain { session: 1 });
        assert!(new.heard_nothing(&studio), "{address}, once it has said");
        assert!(old.stays_silent());
        studio.worker.shutdown();
    }
}

/// The commands of one commit are one bundle, in order.
#[test]
fn a_group_leaves_as_one_bundle() {
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    renderer.describe(studio.port, 12, Some(A));
    studio.issued_becomes(Issued::Guarded(A));
    studio.tx.grouped(|| {
        for value in [1.0, 2.0, 3.0] {
            studio.tx.send(edit(value)).unwrap();
        }
    });
    let sent = renderer.next().expect("the group");
    let bundle = as_bundle(&sent);
    assert_eq!(well_formed(bundle).0, A);
    let values: Vec<_> = bundle.content[1..]
        .iter()
        .map(|packet| match packet {
            OscPacket::Message(m) => m.args.clone(),
            OscPacket::Bundle(_) => unreachable!(),
        })
        .collect();
    assert_eq!(
        values,
        [1.0, 2.0, 3.0].map(|value| vec![OscType::Float(value)])
    );
    assert!(
        renderer.heard_nothing(&studio),
        "one packet, nothing after it"
    );
    studio.worker.shutdown();
}

/// What is known to be for another engine is not sent at all: a guarded
/// command when an older engine is registered with (a bundle there would
/// feed head tracking), a plain one when an engine that checks guards is.
#[test]
fn a_command_for_another_kind_of_engine_is_not_sent() {
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    renderer.describe(studio.port, 11, None);
    studio.issued_becomes(Issued::Plain { session: 0 });
    studio.tx.send_as(Issued::Guarded(A), edit(1.0)).unwrap();
    assert!(renderer.heard_nothing(&studio));
    renderer.describe(studio.port, 12, Some(A));
    studio.issued_becomes(Issued::Guarded(A));
    studio
        .tx
        .send_as(Issued::Plain { session: 0 }, edit(2.0))
        .unwrap();
    assert!(renderer.heard_nothing(&studio));
    studio.worker.shutdown();
}

/// A command issued for an older engine cannot be guarded: queued behind a
/// reconnection, it is not sent to the renderer that answers after it,
/// whatever that one is.
#[test]
fn a_plain_command_queued_behind_a_reconnection_is_not_sent() {
    for revision in [11, 12] {
        let old = Renderer::new();
        let new = Renderer::new();
        let mut studio = studio(&old);
        old.describe(studio.port, 11, None);
        studio.issued_becomes(Issued::Plain { session: 0 });
        {
            let _frame = studio.stats.apply_gate.lock();
            studio
                .tx
                .send(Control::Reconnect {
                    request: 1,
                    target: new.addr(),
                })
                .unwrap();
            studio.tx.send(edit(1.0)).unwrap();
        }
        // The reconnection is made before the new renderer speaks.
        studio.issued_becomes(Issued::Unknown { session: 1 });
        let owner = (revision >= 12).then_some(A);
        new.describe(studio.port, revision, owner);
        studio.issued_becomes(match owner {
            Some(owner) => Issued::Guarded(owner),
            None => Issued::Plain { session: 1 },
        });
        assert!(new.heard_nothing(&studio), "revision {revision}");
        assert!(old.stays_silent(), "revision {revision}");
        studio.worker.shutdown();
    }
}

/// A command issued before the renderer said what it is (a model made
/// anew: nothing of it is shown) is never sent plain to a renderer that
/// may check guards: it waits. One that says revision 12 and no pair yet
/// keeps it waiting; the pair sends it, guarded for that pair. One that
/// says it is older gets it plain.
#[test]
fn a_command_issued_before_the_renderer_said_what_it_is_waits() {
    // Revision 12: held through the capabilities, sent with the pair.
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    studio.tx.send(edit(1.0)).unwrap();
    assert!(renderer.heard_nothing(&studio), "nothing is known yet");
    renderer.say(
        studio.port,
        c::STATE_CAPABILITIES,
        vec![OscType::String(r#"{"contractRevision":12}"#.into())],
    );
    studio.tx.send(edit(2.0)).unwrap();
    assert!(
        renderer.heard_nothing(&studio),
        "revision 12 without its pair: not plain"
    );
    renderer.announce(studio.port, Some(A));
    for value in [1.0, 2.0] {
        let sent = renderer.next().expect("sent once the pair is in");
        let bundle = as_bundle(&sent);
        assert_eq!(well_formed(bundle).0, A);
        assert_eq!(
            bundle.content[1],
            OscPacket::Message(OscMessage {
                addr: c::CONTROL_ROOM_RATIO_REAR.into(),
                args: vec![OscType::Float(value)],
            })
        );
    }
    studio.worker.shutdown();

    // An older renderer: plain, once it has said so.
    let renderer = Renderer::new();
    let mut studio = self::studio(&renderer);
    studio.tx.send(edit(1.0)).unwrap();
    assert!(renderer.heard_nothing(&studio));
    renderer.describe(studio.port, 11, None);
    match renderer.next() {
        Some(OscPacket::Message(m)) => assert_eq!(m.addr, c::CONTROL_ROOM_RATIO_REAR),
        other => panic!("plain, to an older renderer: {other:?}"),
    }
    studio.worker.shutdown();
}

/// Each stale refusal asks for the state again, also one that follows
/// another closely: only the line in the log is said once.
#[test]
fn every_stale_refusal_asks_for_the_state() {
    use super::dispatch::apply_event;
    use super::parser::OscEvent;
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    let refusal = || OscEvent::StateControlError {
        address: super::guard::CONTROL_GUARD.into(),
        code: super::guard::ERROR_STALE_DESTINATION.into(),
        message: "not applied".into(),
    };
    for _ in 0..2 {
        live.state_sync = Default::default();
        apply_event(&mut live, refusal());
        assert!(live.state_sync.is_stale());
    }
    let said = live
        .log
        .iter()
        .filter(|line| line.message.contains("Edit not applied"))
        .count();
    assert_eq!(said, 1);
}

/// Profiles that name another instance than the one acknowledged are
/// another engine's, which its acknowledgement would only say later: the
/// model is made anew, so nothing is stamped with the new pair over the
/// picture of the engine before, and a two-step profile action begun
/// before is not finished on the new one.
#[test]
fn profiles_of_another_instance_start_a_model_anew() {
    use super::dispatch::{ProfileOp, apply_event};
    use super::parser::OscEvent;
    let profiles = |owner: Owner| OscEvent::StateProfiles {
        value: format!(
            r#"{{"active":"a","names":["a","b"],"generation":{},"instance_epoch":{}}}"#,
            owner.profile_generation, owner.instance_epoch
        ),
    };
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    live.app.producer_epoch = Some(A.instance_epoch);
    apply_event(&mut live, profiles(A));
    assert_eq!((live.issued, live.session), (Issued::Guarded(A), 0));
    live.profile_settle = Default::default();
    live.profile_settle.asked_then(
        ProfileOp::Switch("a".into()),
        ProfileOp::Delete("b".into()),
        Instant::now(),
    );
    let other = Owner {
        instance_epoch: A.instance_epoch + 1,
        profile_generation: 0,
    };
    apply_event(&mut live, profiles(other));
    assert_eq!(live.session, 1, "a model made anew");
    assert_eq!(live.issued, Issued::Guarded(other));
    assert_eq!(live.app.producer_epoch, Some(other.instance_epoch));
    assert!(live.profile_settle.take_ready().is_none());

    // The end of a registration gives the second half up as well: the
    // names alone would show the first "done" on whatever answers next.
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    apply_event(&mut live, profiles(A));
    live.profile_settle = Default::default();
    live.profile_settle.asked_then(
        ProfileOp::Switch("a".into()),
        ProfileOp::Delete("b".into()),
        Instant::now(),
    );
    end_registration(&mut live);
    apply_event(&mut live, profiles(b()));
    assert!(live.profile_settle.take_ready().is_none());
}

/// What the listener sends for itself stays plain: a state refresh cannot
/// be guarded, and the metering choice is the session's.
#[test]
fn the_sessions_own_requests_stay_plain() {
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    renderer.describe(studio.port, 12, Some(A));
    studio.issued_becomes(Issued::Guarded(A));
    studio.tx.send(Control::RefreshState).unwrap();
    match renderer.next() {
        Some(OscPacket::Message(m)) => assert_eq!(m.addr, c::CONTROL_STATE_REFRESH),
        other => panic!("{other:?}"),
    }
    studio.worker.shutdown();
}

/// What a command is issued under, from what the renderer says of itself,
/// in whichever order it says it.
#[test]
fn the_model_knows_what_a_command_is_issued_under() {
    use super::dispatch::apply_event;
    use super::parser::OscEvent;
    let caps = |revision: u32| OscEvent::StateCapabilities {
        value: format!(r#"{{"contractRevision":{revision}}}"#),
    };
    let profiles = |owner: Option<Owner>| OscEvent::StateProfiles {
        value: match owner {
            Some(owner) => format!(
                r#"{{"active":"a","names":["a"],"generation":{},"instance_epoch":{}}}"#,
                owner.profile_generation, owner.instance_epoch
            ),
            None => r#"{"active":"a","names":["a"]}"#.to_owned(),
        },
    };
    let fresh = || Live::new(crate::model::app_state::AppState::new(Vec::new()));

    // Nothing said yet: unknown.
    let mut live = fresh();
    assert_eq!(live.issued, Issued::Unknown { session: 0 });
    // Revision 12 without its pair yet: still unknown; then the pair.
    apply_event(&mut live, caps(12));
    assert_eq!(live.issued, Issued::Unknown { session: 0 });
    apply_event(&mut live, profiles(Some(A)));
    assert_eq!(live.issued, Issued::Guarded(A));
    // Each announcement moves it.
    apply_event(&mut live, profiles(Some(b())));
    assert_eq!(live.issued, Issued::Guarded(b()));
    // The registration ends: the fields still show that renderer's values,
    // and what is issued meanwhile is for it.
    assert!(live.said);
    end_registration(&mut live);
    assert_eq!(live.engine_revision, None);
    assert_eq!(live.issued, Issued::Guarded(b()));
    // What answers next has not said what it speaks: nothing is sent
    // until it has (`guard::route`).
    assert!(!live.said);
    apply_event(&mut live, caps(12));
    assert!(live.said);
    // Another renderer, or a reconnection: nothing is shown.
    reset_connection_model(&mut live);
    assert_eq!(live.issued, Issued::Unknown { session: 1 });

    // The pair first, the capabilities after: the pair says enough.
    let mut live = fresh();
    apply_event(&mut live, profiles(Some(A)));
    assert_eq!(live.issued, Issued::Guarded(A));
    assert!(!live.said, "the profiles alone do not say what it speaks");
    apply_event(&mut live, caps(12));
    assert!(live.said);
    assert_eq!(live.issued, Issued::Guarded(A));

    // An older renderer: plain, also after its registration ended.
    let mut live = fresh();
    apply_event(&mut live, profiles(None));
    assert_eq!(live.issued, Issued::Unknown { session: 0 });
    apply_event(&mut live, caps(11));
    assert_eq!(live.issued, Issued::Plain { session: 0 });
    end_registration(&mut live);
    assert_eq!(live.issued, Issued::Plain { session: 0 });

    // One that advertises no revision at all: plain once its snapshot ends.
    let mut live = fresh();
    apply_event(&mut live, profiles(None));
    apply_event(&mut live, OscEvent::StateSnapshotComplete);
    assert_eq!(live.issued, Issued::Plain { session: 0 });
}

/// A registered flag alone says nothing of the owner: the stamp follows
/// the model the listener publishes, under the gate a frame holds.
#[test]
fn the_stamp_does_not_move_during_a_frame() {
    let renderer = Renderer::new();
    let mut studio = studio(&renderer);
    renderer.describe(studio.port, 12, Some(A));
    studio.issued_becomes(Issued::Guarded(A));
    {
        let _frame = studio.stats.apply_gate.lock();
        let before = studio.stats.packets.load(Ordering::Relaxed);
        renderer.announce(studio.port, Some(b()));
        // The announcement has arrived, and waits for the frame.
        let deadline = Instant::now() + Duration::from_secs(5);
        while studio.stats.packets.load(Ordering::Relaxed) == before {
            assert!(Instant::now() < deadline, "the announcement arrives");
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(studio.tx.issued(), Issued::Guarded(A));
    }
    studio.issued_becomes(Issued::Guarded(b()));
    studio.worker.shutdown();
}
