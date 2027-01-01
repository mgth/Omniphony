//! Commands through the running listener to a renderer that checks guards, and
//! to one older than them.

use super::issued::Issued;
use super::issued_tests::{Bench, GAIN, PATIENCE, complete, gain_state, message, plain, text};
use super::*;
use crate::osc_contract as contract;

const SINCE: u32 = contract::GUARD_SINCE_REVISION;

/// `/state/profiles` of an engine that checks guards.
fn profiles(epoch: i32, generation: u32) -> OscPacket {
    text(
        contract::STATE_PROFILES,
        format!(
            r#"{{"active":"A","names":["A"],"generation":{generation},"instance_epoch":{epoch}}}"#
        ),
    )
}

fn capabilities(revision: Option<u32>) -> OscPacket {
    let revision = revision.map_or("{}".into(), |r| format!(r#"{{"contractRevision":{r}}}"#));
    text(contract::STATE_CAPABILITIES, revision)
}

impl Bench {
    /// The whole state of an engine that checks guards, and so counts its
    /// state too.
    pub(super) fn say_guarding(&self, epoch: i32, generation: u32) {
        let count = [1, 1, 0, 1].map(OscType::Int).to_vec();
        self.say(vec![
            message(contract::STATE_GENERATION, count),
            capabilities(Some(SINCE)),
            gain_state(0.5),
            profiles(epoch, generation),
            complete(),
        ]);
    }
}

/// The pair and the one control of a guarded bundle.
fn guarded(packet: Option<OscPacket>) -> ((i32, i32), OscMessage) {
    let Some(OscPacket::Bundle(bundle)) = packet else {
        panic!("not a bundle: {packet:?}");
    };
    assert_eq!((bundle.timetag.seconds, bundle.timetag.fractional), (0, 1));
    let [OscPacket::Message(guard), OscPacket::Message(control)] = &bundle.content[..] else {
        panic!("a guard and one control: {bundle:?}");
    };
    assert_eq!(guard.addr, contract::CONTROL_GUARD);
    let [OscType::Int(epoch), OscType::Int(generation)] = guard.args[..] else {
        panic!("{guard:?}");
    };
    ((epoch, generation), control.clone())
}

#[test]
fn an_engine_that_checks_guards_gets_every_command_guarded() {
    let mut bench = Bench::new();
    bench.say_guarding(7, u32::MAX);
    bench.until_known();
    bench.set_gain(0.25);
    let (pair, control) = guarded(bench.next(PATIENCE));
    assert_eq!(pair, (7, -1));
    assert_eq!(control.addr, GAIN);
    assert_eq!(control.args[0], OscType::Float(0.25));
    // Exempt: it is for the renderer that is there.
    bench.send(contract::CONTROL_QUIT, Vec::new());
    assert_eq!(plain(bench.next(PATIENCE)).addr, contract::CONTROL_QUIT);
}

/// The revision before guards, one that predates revisions, and an engine
/// that has no capabilities to announce.
#[test]
fn an_older_engine_gets_plain_messages() {
    for announced in [
        Some(capabilities(Some(SINCE - 1))),
        Some(capabilities(None)),
        None,
    ] {
        let mut bench = Bench::new();
        bench.say(announced.into_iter().chain([complete()]).collect());
        bench.until_known();
        bench.set_gain(0.25);
        assert_eq!(plain(bench.next(PATIENCE)).addr, GAIN);
    }
}

/// Another client switches profile, or another engine takes over, between a
/// command's issue and its send.
#[test]
fn a_command_keeps_the_owner_it_was_issued_for() {
    let mut bench = Bench::new();
    bench.say_guarding(7, 1);
    bench.until_known();
    let known = |pair: (i32, u32)| {
        let mut said = issued::Said::default();
        said.capabilities(Some(SINCE));
        said.profiles(&format!(
            r#"{{"generation":{},"instance_epoch":{}}}"#,
            pair.1, pair.0
        ));
        said.issued()
    };
    for (pair, next) in [((7, 1), (7, 2)), ((7, 2), (8, 1))] {
        let tx = bench.tx.clone();
        tx.pinned(|| {
            bench.say(vec![profiles(next.0, next.1)]);
            bench.until("the next owner", |live| live.said.issued() == known(next));
            bench.set_gain(0.25);
        });
        assert_eq!(guarded(bench.next(PATIENCE)).0, (pair.0, pair.1));
        bench.set_gain(0.25);
        assert_eq!(
            guarded(bench.next(PATIENCE)).0,
            (next.0, next.1.cast_signed())
        );
    }
}

/// A command given for the renderer before a reconnection reaches the next
/// one as the other's, if that one checks guards, or not at all.
#[test]
fn a_reconnection_between_issue_and_send_does_not_restamp() {
    let mut bench = Bench::new();
    bench.say_guarding(7, 1);
    bench.until_known();
    let target = bench.renderer.local_addr().unwrap();
    let reconnect = |bench: &Bench| {
        let request = 1;
        bench
            .tx
            .send(Control::Reconnect { target, request })
            .unwrap();
        bench.until("the model of nothing yet", |live| {
            live.said.issued() == Issued::Unknown
        });
    };
    let tx = bench.tx.clone();
    tx.pinned(|| {
        reconnect(&bench);
        bench.say_guarding(8, 1);
        bench.until_known();
        bench.set_gain(0.25);
    });
    assert_eq!(guarded(bench.next(PATIENCE)).0, (7, 1));

    // To an engine older than guards: it would take a bundle in silence.
    let asked = tx.pinned(|| {
        reconnect(&bench);
        bench.say(vec![capabilities(Some(SINCE - 1)), complete()]);
        bench.until_known();
        let asked = bench.asked_by_now();
        bench.set_gain(0.25);
        asked
    });
    // With nothing more heard from it: the edit is shown and it is not so.
    bench.asked_again(asked, "for the engine before");
    bench.nothing_comes("for the engine before");
    // Lost, and maybe to come back the same.
    tx.pinned(|| {
        bench.say(vec![message(contract::HEARTBEAT_UNKNOWN, vec![])]);
        bench.until("lost", |live| live.said.issued() == Issued::Unknown);
        bench.set_gain(0.25);
        bench.nothing_comes("the link is lost");
    });
    assert!(
        bench
            .log()
            .last()
            .unwrap()
            .contains("the link to the renderer was lost"),
        "{:?}",
        bench.log()
    );
    bench.say(vec![capabilities(Some(SINCE - 1)), complete()]);
    bench.until_known();
    let before = bench.log().len() - 2;
    assert!(
        bench.log()[before].contains("there before"),
        "{:?}",
        bench.log()
    );

    // And from it to one that checks them: never plain there.
    tx.pinned(|| {
        reconnect(&bench);
        bench.say_guarding(9, 1);
        bench.until_known();
        bench.set_gain(0.25);
    });
    bench.nothing_comes("a plain message to an engine that checks guards");
}

/// The link of an engine that checks guards is lost, and it comes back the
/// same: nothing would refuse what went nowhere meanwhile. An edit is not
/// sent, and a stop is given again.
#[test]
fn a_lost_link_makes_an_engine_that_checks_guards_unknown_too() {
    use crate::host::commands::gain;
    use crate::host::services::test_stops;
    let mut bench = Bench::new();
    bench.say_guarding(7, 1);
    bench.until_known();
    let mut state = crate::host::commands::tests::state();
    state.inner = bench.live.clone();
    state.osc_tx = bench.tx.clone();
    gain::control_speaker_test(&state, -1, 0.0, "test_only".into());
    // Into the lost link, as far as anyone knows.
    bench.next(PATIENCE).unwrap();
    bench.say(vec![message(contract::HEARTBEAT_UNKNOWN, vec![])]);
    bench.until("lost", |live| live.said.issued() == Issued::Unknown);
    bench.set_gain(0.25);
    bench.nothing_comes("whoever is there now");
    bench.say_guarding(7, 1);
    bench.until_known();
    test_stops::tick(&state, Instant::now());
    let (pair, control) = guarded(bench.next(PATIENCE));
    assert_eq!(pair, (7, 1));
    assert_eq!(control.addr, contract::CONTROL_SPEAKER_TEST);
}

/// What the engine refuses as stale was shown when it was given: the state is
/// asked for again, and one line says it, in words.
#[test]
fn a_stale_refusal_brings_the_renderers_state_back() {
    let mut bench = Bench::new();
    bench.say_guarding(7, 1);
    bench.until_known();
    let asked = bench.asked_by_now();
    for _ in 0..3 {
        bench.set_gain(0.25);
        guarded(bench.next(PATIENCE));
        bench.say(vec![message(
            contract::STATE_CONTROL_ERROR,
            vec![
                OscType::String(contract::CONTROL_GUARD.into()),
                OscType::String(contract::CONTROL_ERROR_STALE_DESTINATION.into()),
                OscType::String("not applied: …".into()),
            ],
        )]);
    }
    let how = bench.asked_again(asked, "the edit was refused");
    assert_eq!(how, contract::CONTROL_STATE_REFRESH);
    bench.say_guarding(7, 2);
    bench.until("the renderer's gain", |live| {
        live.app.master_gain == Some(0.5)
    });
    let log = bench.log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].contains("the renderer or its profile changed"));
}

/// An upload's messages are commands like any other.
#[test]
fn an_upload_is_guarded_and_never_restamped() {
    let mut bench = Bench::new();
    bench.say_guarding(7, 1);
    bench.until_known();
    let before = bench.live.lock().unwrap().said.issued();
    let transfer = bench.stats.upload_link.begin();
    let begin = Control::SendUpload {
        transfer,
        first: true,
        address: contract::CONTROL_FILE_UPLOAD_BEGIN,
        args: Vec::new(),
        bytes: 0,
    };
    let tx = bench.tx.clone();
    tx.pinned(|| {
        bench.say(vec![profiles(7, 2)]);
        bench.until("the next profile", |live| live.said.issued() != before);
        tx.send(begin).unwrap();
    });
    let (pair, control) = guarded(bench.next(PATIENCE));
    assert_eq!(pair, (7, 1));
    assert_eq!(control.addr, contract::CONTROL_FILE_UPLOAD_BEGIN);
}

/// The engine itself: `OMNIPHONY_TEST_ENGINE=127.0.0.1:<port>`, one of its own
/// for the test, which creates a profile in it.
#[test]
#[ignore = "needs a running engine"]
fn a_real_engine_applies_a_guarded_command_and_refuses_a_stale_one() {
    let target = std::env::var("OMNIPHONY_TEST_ENGINE").expect("an engine");
    let bench = Bench::new();
    let target = resolve(&target).unwrap();
    bench
        .tx
        .send(Control::Reconnect { target, request: 1 })
        .unwrap();
    bench.until("its state", |live| {
        matches!(live.said.issued(), Issued::Guarded(_))
            && live.app.osc_snapshot_ready
            && live.app.master_gain.is_some()
    });
    let before = bench.live.lock().unwrap().said.issued();

    // Applied: the value comes back from the engine, not from here.
    let gain = |value: f32| vec![OscType::Float(value), OscType::Int(1)];
    bench.live.lock().unwrap().app.master_gain = None;
    bench.send(GAIN, gain(0.25));
    bench.until("the gain applied", |live| {
        live.app.master_gain == Some(0.25)
    });

    let tx = bench.tx.clone();
    tx.pinned(|| {
        let name = format!("guard-{}", std::process::id());
        bench.send(
            contract::CONTROL_PROFILE_CREATE,
            vec![OscType::String(name)],
        );
        bench.until("the profile operation moved the generation", |live| {
            live.said.issued() != before
        });
        bench.set_gain(0.75);
    });
    let log = |live: &Live| {
        let stale = |line: &crate::model::log_lines::LogLine| {
            line.message.contains("a change was not applied")
        };
        live.log.iter().any(stale)
    };
    bench.until("the refusal", log);
    // The refusal had the state asked for again: the edit is shown no more.
    bench.until("the engine's own gain", |live| {
        live.app.master_gain == Some(0.25)
    });
}
