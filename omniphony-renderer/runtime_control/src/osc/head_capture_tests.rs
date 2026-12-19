use super::*;
use renderer::binaural::{HeadPose, HeadTrackingSource};

fn message(addr: &str, args: Vec<OscType>) -> OscMessage {
    OscMessage {
        addr: addr.to_string(),
        args,
    }
}

/// After a switch to another source, neither a recenter nor a calibration
/// step takes (or writes to the file) a pose of the source before.
#[test]
fn a_capture_waits_for_a_sample_of_the_source_in_use() {
    let ctx = RuntimeControlContext::new(crate::test_support::fixture_control());
    let select = |source| ctx.renderer.live.write().binaural.tracking.source = source;
    let feed = || {
        ctx.renderer.live.write().binaural.tracking.ingest(
            HeadPose::from_euler_deg(90.0, 0.0, 0.0),
            HeadPose::identity(),
            std::time::Instant::now(),
        );
    };
    let reference = || ctx.renderer.live.read().binaural.tracking.reference;
    let recenter = || {
        let msg = message(osc_contract::CONTROL_HEAD_RECENTER, vec![]);
        head_recenter(&msg, &ctx).unwrap()
    };
    let front = || {
        let front = vec![OscType::String("front".into())];
        let msg = message(osc_contract::CONTROL_HEAD_CALIBRATE, front);
        head_calibrate(&msg, &ctx).unwrap()
    };
    select(HeadTrackingSource::Sony);
    feed();
    select(HeadTrackingSource::Nx);
    let before = reference();
    for effects in [recenter(), front()] {
        assert!(effects.persist.is_empty());
        assert_eq!(effects.rejected, None);
        assert!(effects.not_applied.unwrap().contains("refused"));
        assert_eq!(reference(), before);
    }
    feed();
    let captured = recenter();
    assert_eq!(
        (
            captured.persist.len(),
            captured.rejected,
            captured.not_applied
        ),
        (1, None, None)
    );
    assert_ne!(reference(), before);
    assert_eq!(front().persist.len(), 1);

    // No tracking in use: the manual pose goes back to forward, and the
    // reference is left alone.
    {
        let mut live = ctx.renderer.live.write();
        live.binaural.tracking.source = HeadTrackingSource::Osc;
        live.binaural.tracking.address = None;
        live.binaural.head_pose = HeadPose::from_euler_deg(30.0, 0.0, 0.0);
    }
    let before = reference();
    assert!(recenter().persist.is_empty());
    assert_eq!(reference(), before);
    let live = ctx.renderer.live.read();
    assert_eq!(live.binaural.head_pose, HeadPose::identity());
}

// ── Every capture refusal is `not_applied`, never `invalid_arguments` ──
//
// A well-formed recenter or calibration step that the tracker's poses do
// not support is not applied; only a malformed command is invalid.

fn tracked(source: HeadTrackingSource) -> RuntimeControlContext {
    let ctx = RuntimeControlContext::new(crate::test_support::fixture_control());
    {
        let mut live = ctx.renderer.live.write();
        live.binaural.tracking.source = source;
        if source == HeadTrackingSource::Osc {
            live.binaural.tracking.address = Some("/head".into());
        }
    }
    ctx
}

fn feed(ctx: &RuntimeControlContext, yaw: f32, pitch: f32) {
    ctx.renderer.live.write().binaural.tracking.ingest(
        HeadPose::from_euler_deg(yaw, pitch, 0.0),
        HeadPose::identity(),
        std::time::Instant::now(),
    );
}

fn calibrate(ctx: &RuntimeControlContext, args: Vec<OscType>) -> ControlEffects {
    let msg = message(osc_contract::CONTROL_HEAD_CALIBRATE, args);
    head_calibrate(&msg, ctx).unwrap()
}

fn step(ctx: &RuntimeControlContext, step: &str) -> ControlEffects {
    calibrate(ctx, vec![OscType::String(step.into())])
}

fn recenter(ctx: &RuntimeControlContext) -> ControlEffects {
    let msg = message(osc_contract::CONTROL_HEAD_RECENTER, vec![]);
    head_recenter(&msg, ctx).unwrap()
}

#[track_caller]
fn assert_not_applied(effects: ControlEffects, reason: &str) {
    assert_eq!(effects.rejected, None, "not invalid arguments");
    let got = effects.not_applied.expect("not applied");
    assert!(got.contains(reason), "{got:?} lacks {reason:?}");
    assert!(effects.persist.is_empty(), "nothing written");
}

#[test]
fn a_recenter_with_no_sample_is_not_applied_for_every_tracked_source() {
    for source in [
        HeadTrackingSource::Osc,
        HeadTrackingSource::Nx,
        HeadTrackingSource::Sony,
    ] {
        assert_not_applied(recenter(&tracked(source)), "not sent a pose yet");
    }
}

#[test]
fn a_calibration_step_with_no_sample_is_not_applied() {
    for name in ["front", "left", "up"] {
        let ctx = tracked(HeadTrackingSource::Nx);
        assert_not_applied(step(&ctx, name), "not sent a pose yet");
    }
}

#[test]
fn a_left_turn_before_looking_ahead_is_not_applied() {
    let ctx = tracked(HeadTrackingSource::Nx);
    feed(&ctx, 90.0, 0.0);
    assert_not_applied(step(&ctx, "left"), "look ahead first");
}

#[test]
fn a_left_step_without_a_turn_is_not_applied() {
    let ctx = tracked(HeadTrackingSource::Sony);
    feed(&ctx, 0.0, 0.0);
    assert!(step(&ctx, "front").not_applied.is_none());
    assert_not_applied(step(&ctx, "left"), "did not turn");
}

#[test]
fn an_up_step_before_the_turn_is_not_applied() {
    let ctx = tracked(HeadTrackingSource::Nx);
    feed(&ctx, 0.0, 0.0);
    assert!(step(&ctx, "front").not_applied.is_none());
    feed(&ctx, 0.0, 30.0);
    assert_not_applied(step(&ctx, "up"), "then turn left");
}

#[test]
fn an_up_step_without_a_nod_is_not_applied() {
    let ctx = tracked(HeadTrackingSource::Nx);
    feed(&ctx, 0.0, 0.0);
    assert!(step(&ctx, "front").not_applied.is_none());
    feed(&ctx, 90.0, 0.0);
    assert!(step(&ctx, "left").not_applied.is_none());
    feed(&ctx, 0.0, 0.0);
    assert_not_applied(step(&ctx, "up"), "did not nod");
}

#[test]
fn a_nod_along_the_turn_axis_is_not_applied() {
    let ctx = tracked(HeadTrackingSource::Osc);
    feed(&ctx, 0.0, 0.0);
    assert!(step(&ctx, "front").not_applied.is_none());
    feed(&ctx, 90.0, 0.0);
    assert!(step(&ctx, "left").not_applied.is_none());
    feed(&ctx, 45.0, 0.0);
    assert_not_applied(step(&ctx, "up"), "along the turn's axis");
}

/// The control case: the same steps, well taken, complete the
/// calibration, so the refusals above are the poses' and not the setup's.
#[test]
fn a_full_calibration_is_applied() {
    let ctx = tracked(HeadTrackingSource::Nx);
    feed(&ctx, 0.0, 0.0);
    assert!(step(&ctx, "front").not_applied.is_none());
    feed(&ctx, 90.0, 0.0);
    assert!(step(&ctx, "left").not_applied.is_none());
    feed(&ctx, 0.0, 30.0);
    let done = step(&ctx, "up");
    assert_eq!((done.rejected, done.not_applied), (None, None));
    assert!(!done.persist.is_empty());
}

#[test]
fn a_malformed_calibration_is_invalid_arguments() {
    let ctx = tracked(HeadTrackingSource::Nx);
    feed(&ctx, 0.0, 0.0);
    for args in [
        vec![],
        vec![OscType::String("junk".into())],
        vec![OscType::Int(1)],
    ] {
        let effects = calibrate(&ctx, args);
        assert_eq!(effects.not_applied, None);
        assert!(effects.rejected.unwrap().contains("expects"));
    }
}
