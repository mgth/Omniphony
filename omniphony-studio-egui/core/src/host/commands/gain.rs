//! Gain & mute controls: per-speaker / per-object / master gain, object and
//! speaker mute, loudness compensation and auto-gain. The realtime gain commands
//! stamp a monotonic sequence number so the renderer can drop stale updates.
//!
//! Each command forwards a value to the renderer over OSC.

use super::OscControlMsg;
use super::{SharedState, send_control, send_json_control};
use crate::host::services::test_stops::{self, Test};
use crate::osc::dispatch::Live;
use crate::osc_contract;
use std::sync::atomic::Ordering;

pub fn control_speaker_gain(state: &SharedState, id: i32, gain: f32) {
    let clamped = gain.max(0.0).min(2.0);
    state
        .inner
        .lock()
        .unwrap()
        .app
        .speaker_gains
        .insert(id.max(0).to_string(), f64::from(clamped));
    let seq = state.realtime_seq.fetch_add(1, Ordering::Relaxed) + 1;
    send_control(
        &state.osc_tx,
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_REALTIME_SPEAKER_GAIN.to_string(),
            args: vec![
                rosc::OscType::Int(id),
                rosc::OscType::Float(clamped),
                rosc::OscType::Int(seq),
            ],
        },
    );
}

pub fn control_object_mute(state: &SharedState, id: i32, muted: i32) {
    set_object_mute_local(state, &id.to_string(), muted != 0);
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: format!("{}{id}/mute", osc_contract::CONTROL_OBJECT_PREFIX),
            value: if muted != 0 { 1 } else { 0 },
        },
    );
}

pub fn control_speaker_mute(state: &SharedState, id: i32, muted: i32) {
    control_speaker_mutes(state, &[(id, muted != 0)]);
}

/// Mute or unmute several speakers at once: `(id, muted)` for each, in one
/// message.
///
/// The renderer answers every speakers-config message with the whole live
/// state. A solo sent a speaker at a time was answered once per other
/// speaker: 127 snapshots of some 65 kB each on a 128-speaker layout, for one
/// click.
pub fn control_speaker_mutes(state: &SharedState, mutes: &[(i32, bool)]) {
    if mutes.is_empty() {
        return;
    }
    {
        let mut live = state.inner.lock().unwrap();
        for &(id, muted) in mutes {
            live.app
                .speaker_mutes
                .insert(id.to_string(), u8::from(muted));
        }
    }
    let edits: Vec<serde_json::Value> = mutes
        .iter()
        .map(|&(id, muted)| serde_json::json!({ "id": id.max(0), "muted": muted }))
        .collect();
    send_json_control(
        &state.osc_tx,
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        serde_json::json!({ "speakerEdits": edits }),
    );
}

pub fn control_master_gain(state: &SharedState, gain: f32) {
    let clamped = gain.max(0.0).min(2.0);
    state.inner.lock().unwrap().app.master_gain = Some(f64::from(clamped));
    let seq = state.realtime_seq.fetch_add(1, Ordering::Relaxed) + 1;
    send_control(
        &state.osc_tx,
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_REALTIME_MASTER_GAIN.to_string(),
            args: vec![rosc::OscType::Float(clamped), rosc::OscType::Int(seq)],
        },
    );
}

/// Mute an object in the model without telling the renderer, for a source
/// this side owns: the injected test source is not addressable by index, so
/// `control_object_mute` would send it as `NaN`. Its signal is stopped by
/// whoever owns the transport.
pub fn set_object_mute_local(state: &SharedState, id: &str, muted: bool) {
    state
        .inner
        .lock()
        .unwrap()
        .app
        .object_mutes
        .insert(id.to_owned(), u8::from(muted));
}

pub fn control_loudness(state: &SharedState, enable: i32) {
    state.inner.lock().unwrap().app.loudness = Some(u8::from(enable != 0));
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_LOUDNESS.to_string(),
            value: if enable != 0 { 1 } else { 0 },
        },
    );
}

pub fn control_auto_gain(state: &SharedState, enable: i32) {
    state.inner.lock().unwrap().app.auto_gain = Some(enable != 0);
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_AUTO_GAIN.to_string(),
            value: if enable != 0 { 1 } else { 0 },
        },
    );
}

pub fn control_auto_gain_ceiling(state: &SharedState, db: f32) {
    let clamped = db.clamp(-12.0, 0.0);
    state.inner.lock().unwrap().app.auto_gain_ceiling_db = Some(f64::from(clamped));
    send_control(
        &state.osc_tx,
        OscControlMsg::SendFloat {
            address: osc_contract::CONTROL_AUTO_GAIN_CEILING.to_string(),
            value: clamped,
        },
    );
}

/// Start or stop the per-speaker test signal (band-limited pink noise).
///
/// `id < 0` stops any running test. The trigger policy — hold, fixed burst or
/// toggle — lives in the UI, so this is the whole renderer-facing contract:
/// start this speaker, or stop.
/// Arm/disarm the speaker-test idle feed: while armed the renderer fabricates
/// silence input frames when nothing is playing, so the output chain is warm
/// and a test is heard immediately. The arm expires renderer-side after a
/// keepalive window; the UI re-sends it periodically while the Test pane is
/// open.
pub fn control_speaker_test_idle_feed(state: &SharedState, enable: bool) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendInt {
            address: osc_contract::CONTROL_SPEAKER_TEST_IDLE_FEED.to_string(),
            value: if enable { 1 } else { 0 },
        },
    );
}

/// Place (or stop) the object test signal. Whether the message is sent now:
/// if not, a start is lost, and anything else waits for the renderer.
///
/// Sent once per pointer move while the user drags the object across a face, so
/// it stays a plain fire-and-forget message: the renderer ramps to the new
/// position without restarting the noise, which is what makes dragging audible
/// as movement rather than as a series of clicks.
#[allow(clippy::too_many_arguments)]
pub fn control_object_test(
    state: &SharedState,
    ask: TestAsk,
    x: f32,
    y: f32,
    z: f32,
    level: f32,
    size: f32,
    isolation: String,
    signal: String,
) -> bool {
    let args = vec![
        rosc::OscType::Int(i32::from(ask != TestAsk::Stop)),
        // Clamped here as well as renderer-side, same reasoning as the
        // speaker test: a stray UI value must not reach the audio path.
        rosc::OscType::Float(x.clamp(-1.0, 1.0)),
        rosc::OscType::Float(y.clamp(-1.0, 1.0)),
        rosc::OscType::Float(z.clamp(-1.0, 1.0)),
        rosc::OscType::Float(level.clamp(0.0, 1.0)),
        rosc::OscType::Float(size.clamp(0.0, 1.0)),
        rosc::OscType::String(isolation),
        rosc::OscType::String(signal),
    ];
    control_test(state, Test::Object, ask, args)
}

/// Set the object test's orbit.
///
/// Its own command rather than more arguments on `control_object_test`, for the
/// same reason the OSC address is separate: that one fires on every pointer
/// move while dragging, and this changes only when a knob does.
pub fn control_object_test_rotation(
    state: &SharedState,
    axis: String,
    radius: f32,
    period: f32,
    azimuth: f32,
    elevation: f32,
) {
    let args = vec![
        rosc::OscType::String(axis),
        rosc::OscType::Float(radius.clamp(0.0, 4.0)),
        rosc::OscType::Float(period.clamp(0.05, 600.0)),
        rosc::OscType::Float(azimuth),
        rosc::OscType::Float(elevation),
    ];
    control_test(state, Test::Orbit, TestAsk::Change, args);
}

/// Choose (or clear, with an empty path) the WAV file the `clip` signal plays.
///
/// Its own command for the same reason the orbit has one: the placement message
/// fires on every pointer move, and a file path is a long argument to restate.
/// The renderer answers on `/omniphony/state/object_test/clip`, including when
/// it refuses the file.
pub fn control_object_test_clip(state: &SharedState, path: String) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_OBJECT_TEST_CLIP.to_string(),
            value: path,
        },
    );
}

pub fn control_speaker_test(state: &SharedState, id: i32, level: f32, isolation: String) {
    let given = give_speaker_test(
        state,
        &mut state.inner.lock().unwrap(),
        id,
        level,
        isolation,
    );
    if !given {
        (state.waker)();
    }
}

/// [`control_speaker_test`] with the model held, for a start to be recorded
/// with it. Whether it is sent.
pub(crate) fn give_speaker_test(
    state: &SharedState,
    live: &mut Live,
    id: i32,
    level: f32,
    isolation: String,
) -> bool {
    let args = vec![
        rosc::OscType::Int(id),
        // Clamped here as well as renderer-side: this drives a speaker,
        // and a stray value from the UI must not reach the audio path.
        rosc::OscType::Float(level.clamp(0.0, 1.0)),
        rosc::OscType::String(isolation),
    ];
    let ask = if id >= 0 {
        TestAsk::Start
    } else {
        TestAsk::Stop
    };
    test_stops::give(state, live, Test::Speaker, ask, args)
}

/// What a test's message asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestAsk {
    Start,
    /// Go on as now shown.
    Change,
    Stop,
}

/// Give a test's message, which waits for a renderer that is not known unless
/// it starts the test. Whether it is sent now.
fn control_test(state: &SharedState, test: Test, ask: TestAsk, args: Vec<rosc::OscType>) -> bool {
    let given = test_stops::give(state, &mut state.inner.lock().unwrap(), test, ask, args);
    if !given {
        (state.waker)();
    }
    given
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::commands::tests::state_with_outbox;
    use std::sync::Arc;

    /// A solo on a wide layout is one message, not one per speaker: every
    /// mute rides it, and the model has them all at once.
    #[test]
    fn several_speaker_mutes_are_one_message() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        let mutes: Vec<(i32, bool)> = (0..128).map(|id| (id, id != 5)).collect();
        control_speaker_mutes(&state, &mutes);

        let sent: Vec<crate::osc::Control> = rx.try_iter().collect();
        assert_eq!(sent.len(), 1, "one message for 128 speakers");
        let crate::osc::Control::Send { address, args } = &sent[0] else {
            panic!("not a control message");
        };
        assert_eq!(address, osc_contract::CONTROL_CONFIG_SPEAKERS);
        let [rosc::OscType::String(json)] = args.as_slice() else {
            panic!("not a JSON document: {args:?}");
        };
        let document: serde_json::Value = serde_json::from_str(json).unwrap();
        let edits = document["speakerEdits"].as_array().unwrap();
        assert_eq!(edits.len(), 128);
        assert_eq!(edits[5], serde_json::json!({ "id": 5, "muted": false }));
        assert_eq!(edits[127], serde_json::json!({ "id": 127, "muted": true }));

        let live = state.inner.lock().unwrap();
        assert_eq!(live.app.speaker_mutes.len(), 128);
        assert_eq!(live.app.speaker_mutes["5"], 0);
        assert_eq!(live.app.speaker_mutes["127"], 1);
    }

    /// "Mute static objects" goes only to an engine that knows it; turned
    /// off, it leaves the renderer's hold as it is.
    #[test]
    fn mute_static_objects_is_sent_only_to_an_engine_that_knows_it() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        control_mute_static_objects(&state, true, Some(500.0));
        assert_eq!(rx.try_iter().count(), 0, "no capabilities yet");
        state.inner.lock().unwrap().app.producer_capabilities = Some(serde_json::json!({
            "contractRevision": osc_contract::MUTE_STATIC_OBJECTS_SINCE_REVISION - 1
        }));
        control_mute_static_objects(&state, true, Some(500.0));
        assert_eq!(rx.try_iter().count(), 0, "an older engine");
        assert!(!state.inner.lock().unwrap().app.mute_static_objects);

        state.inner.lock().unwrap().app.producer_capabilities = Some(serde_json::json!({
            "contractRevision": osc_contract::MUTE_STATIC_OBJECTS_SINCE_REVISION
        }));
        control_mute_static_objects(&state, true, Some(10.0));
        control_mute_static_objects(&state, false, None);
        let args: Vec<Vec<rosc::OscType>> = rx
            .try_iter()
            .map(|control| match control {
                crate::osc::Control::Send { address, args } => {
                    assert_eq!(address, osc_contract::CONTROL_MUTE_STATIC_OBJECTS);
                    args
                }
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            args,
            [
                vec![
                    rosc::OscType::Int(1),
                    rosc::OscType::Float(STATIC_HOLD_MS_MIN)
                ],
                vec![rosc::OscType::Int(0)],
            ]
        );
        let live = state.inner.lock().unwrap();
        assert!(!live.app.mute_static_objects);
        assert_eq!(live.app.static_objects_hold_ms, STATIC_HOLD_MS_MIN);
    }

    #[test]
    fn no_mute_to_change_sends_nothing() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        control_speaker_mutes(&state, &[]);
        assert_eq!(rx.try_iter().count(), 0);
    }
}

/// Set the box sources must sit in to be heard (`/control/source_bounds`).
///
/// Sent once per pointer move while an edge is dragged, so the model takes the
/// value at once — the panel and the scene draw from it — and the renderer's
/// echo, clamped the same way, confirms it. Transient, like a mute: no Save is
/// for it and the renderer forgets it at restart.
pub fn control_source_bounds(state: &SharedState, bounds: crate::model::app_state::SourceBounds) {
    let mut bounds = bounds;
    for axis in 0..3 {
        let lo = bounds.min[axis].clamp(-1.0, 1.0);
        let hi = bounds.max[axis].clamp(-1.0, 1.0);
        bounds.min[axis] = lo.min(hi);
        bounds.max[axis] = lo.max(hi);
    }
    state.inner.lock().unwrap().app.source_bounds = bounds;
    send_control(
        &state.osc_tx,
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_SOURCE_BOUNDS.to_string(),
            args: vec![
                rosc::OscType::Int(i32::from(bounds.enabled)),
                rosc::OscType::Float(bounds.min[0]),
                rosc::OscType::Float(bounds.max[0]),
                rosc::OscType::Float(bounds.min[1]),
                rosc::OscType::Float(bounds.max[1]),
                rosc::OscType::Float(bounds.min[2]),
                rosc::OscType::Float(bounds.max[2]),
            ],
        },
    );
}

/// "Mute static objects" (`/control/mute_static_objects`): while `on`, only
/// what moves is heard — the bed and every object at rest are muted. An object
/// still moves for `hold_ms` after its last move ends (clamped to 40 ms – 5 s,
/// as the renderer clamps it); `None` leaves the renderer's hold as it is.
///
/// The model takes the values at once — the switch, the object list and the
/// scene draw from them — and the renderer's echo confirms them; a refusal
/// puts back what it last echoed (`static_objects_confirmed`). Nothing is
/// sent to an engine that predates the control. Transient, like a mute: no
/// Save is for it and the renderer forgets it at restart; the hold the
/// Studio turns it on with is its own to remember (a test-tool setting).
pub fn control_mute_static_objects(state: &SharedState, on: bool, hold_ms: Option<f32>) {
    let hold_ms = hold_ms.map(|ms| {
        if ms.is_finite() {
            ms.clamp(STATIC_HOLD_MS_MIN, STATIC_HOLD_MS_MAX)
        } else {
            STATIC_HOLD_MS_DEFAULT
        }
    });
    {
        let mut inner = state.inner.lock().unwrap();
        if !inner.app.supports_mute_static_objects() {
            return;
        }
        inner.app.mute_static_objects = on;
        if let Some(hold_ms) = hold_ms {
            inner.app.static_objects_hold_ms = hold_ms;
        }
    }
    let mut args = vec![rosc::OscType::Int(i32::from(on))];
    args.extend(hold_ms.map(rosc::OscType::Float));
    send_control(
        &state.osc_tx,
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_MUTE_STATIC_OBJECTS.to_string(),
            args,
        },
    );
}

/// The range of the static-object hold, in ms: the renderer's
/// (`StaticObjectMute`).
pub const STATIC_HOLD_MS_MIN: f32 = 40.0;
pub const STATIC_HOLD_MS_MAX: f32 = 5000.0;
pub const STATIC_HOLD_MS_DEFAULT: f32 = 250.0;
