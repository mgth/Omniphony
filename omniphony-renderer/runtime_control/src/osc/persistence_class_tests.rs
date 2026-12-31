//! What a write does to the Save button (docs/persistence-policy.md).

use super::*;

fn apply(addr: &str, args: Vec<OscType>) -> (ControlEffects, RuntimeControlContext) {
    let ctx = RuntimeControlContext::new(crate::test_support::fixture_control());
    let msg = OscMessage {
        addr: addr.to_string(),
        args,
    };
    let effects = apply_simple_osc_control(&msg, &ctx).expect("handled");
    (effects, ctx)
}

/// Mutes and a manual head pose are listening gestures: published to
/// every client, never saved, so they must not light the Save button.
#[test]
fn transient_writes_leave_the_config_clean() {
    let (effects, ctx) = apply(
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        vec![OscType::String(
            r#"{"speakerEdits":[{"id":0,"muted":true}]}"#.into(),
        )],
    );
    assert!(!effects.mark_dirty, "speaker mute");
    assert!(effects.publish_only, "speaker mute is still published");
    assert!(ctx.renderer.live.read().speakers[&0].muted);

    let (effects, _) = apply(
        osc_contract::CONTROL_HEAD_ORIENTATION,
        vec![
            OscType::Float(30.0),
            OscType::Float(0.0),
            OscType::Float(0.0),
        ],
    );
    assert!(!effects.mark_dirty, "head orientation");
    assert!(effects.publish_only);

    let (effects, ctx) = apply(
        &format!("{}3/mute", osc_contract::CONTROL_OBJECT_PREFIX),
        vec![OscType::Int(1)],
    );
    assert!(!effects.mark_dirty, "object mute");
    assert_eq!(
        effects.broadcasts.len(),
        1,
        "object mute is still published"
    );
    assert!(ctx.renderer.live.read().objects[&3].muted);

    let (effects, ctx) = apply(
        osc_contract::CONTROL_SOURCE_BOUNDS,
        vec![
            OscType::Int(1),
            OscType::Float(0.5),
            OscType::Float(-0.5),
            OscType::Float(-1.0),
            OscType::Float(1.0),
            OscType::Float(0.0),
            OscType::Float(2.0),
        ],
    );
    assert!(!effects.mark_dirty, "source bounds");
    assert!(effects.publish_only, "source bounds are still published");
    let bounds = ctx.renderer.live.read().source_bounds;
    assert!(bounds.enabled);
    assert_eq!(bounds.min, [-0.5, -1.0, 0.0], "ordered and clamped");
    assert_eq!(bounds.max, [0.5, 1.0, 1.0]);
    let echoed = &effects.broadcasts[0];
    assert_eq!(echoed.addr, osc_contract::STATE_SOURCE_BOUNDS);
    match &echoed.value {
        BroadcastValue::Args(args) => assert_eq!(*args, source_bounds_args(&bounds)),
        other => panic!("source bounds echoed as {other:?}"),
    }
}

/// "Mute static objects" is transient: published, echoed with its hold as
/// clamped, never dirtying; a hold left out keeps its value.
#[test]
fn mute_static_objects_is_transient_and_echoed() {
    let (effects, ctx) = apply(
        osc_contract::CONTROL_MUTE_STATIC_OBJECTS,
        vec![OscType::Int(1), OscType::Float(10.0)],
    );
    assert!(!effects.mark_dirty);
    assert!(effects.publish_only, "it is still published");
    let mute = ctx.renderer.live.read().static_objects;
    assert!(mute.enabled);
    assert_eq!(mute.hold_secs, 0.04, "clamped to its shortest");
    let echoed = &effects.broadcasts[0];
    assert_eq!(echoed.addr, osc_contract::STATE_MUTE_STATIC_OBJECTS);
    match &echoed.value {
        BroadcastValue::Args(args) => assert_eq!(*args, mute_static_objects_args(&mute)),
        other => panic!("echoed as {other:?}"),
    }

    let (_, ctx) = apply(
        osc_contract::CONTROL_MUTE_STATIC_OBJECTS,
        vec![OscType::Int(0)],
    );
    let mute = ctx.renderer.live.read().static_objects;
    assert!(!mute.enabled);
    assert_eq!(
        mute.hold_secs,
        renderer::live_params::StaticObjectMute::DEFAULT_HOLD_SECS,
        "a hold left out keeps its value"
    );

    let (effects, ctx) = apply(osc_contract::CONTROL_MUTE_STATIC_OBJECTS, vec![]);
    assert!(effects.rejected.is_some(), "it takes a value");
    assert!(!ctx.renderer.live.read().static_objects.enabled);
}

/// A hold that is given but is no finite number is refused whole: the
/// switch and the hold keep their values.
#[test]
fn mute_static_objects_refuses_a_malformed_hold() {
    for hold in [
        OscType::String("junk".into()),
        OscType::Float(f32::NAN),
        OscType::Double(f64::INFINITY),
    ] {
        let (_, ctx) = apply(
            osc_contract::CONTROL_MUTE_STATIC_OBJECTS,
            vec![OscType::Int(1), OscType::Float(1200.0)],
        );
        let msg = OscMessage {
            addr: osc_contract::CONTROL_MUTE_STATIC_OBJECTS.to_string(),
            args: vec![OscType::Int(0), hold.clone()],
        };
        let effects = apply_simple_osc_control(&msg, &ctx).expect("handled");
        assert!(effects.rejected.is_some(), "{hold:?} is refused");
        assert!(effects.broadcasts.is_empty(), "{hold:?}: nothing echoed");
        let mute = ctx.renderer.live.read().static_objects;
        assert!(mute.enabled, "{hold:?}: the switch is unchanged");
        assert_eq!(mute.hold_secs, 1.2, "{hold:?}: the hold is unchanged");
    }
}

/// A speaker past the layout, an object index past any stream, or an
/// unmute of an object nothing was set for: nothing is stored, so a
/// sender cannot grow the live maps.
#[test]
fn controls_naming_nothing_store_nothing() {
    let ctx = RuntimeControlContext::new(crate::test_support::fixture_control());
    let send = |addr: &str, args: Vec<OscType>| {
        let msg = OscMessage {
            addr: addr.to_string(),
            args,
        };
        apply_simple_osc_control(&msg, &ctx).expect("handled")
    };
    let past = ctx.renderer.editable_layout().speakers.len();
    let effects = send(
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        vec![OscType::String(format!(
            r#"{{"speakerEdits":[{{"id":{past},"muted":true,"delayMs":2.5}},{{"id":1000000,"delayMs":1.0}}]}}"#
        ))],
    );
    assert!(!effects.mark_dirty);
    assert!(ctx.renderer.live.read().speakers.is_empty());

    let mute = |idx: usize, on: i32| {
        send(
            &format!("{}{idx}/mute", osc_contract::CONTROL_OBJECT_PREFIX),
            vec![OscType::Int(on)],
        )
    };
    mute(MAX_OBJECT_INDEX, 1);
    mute(usize::MAX, 1);
    mute(7, 0);
    assert!(ctx.renderer.live.read().objects.is_empty());
    // One that may still appear is kept, and its unmute applies.
    mute(MAX_OBJECT_INDEX - 1, 1);
    mute(MAX_OBJECT_INDEX - 1, 0);
    assert!(!ctx.renderer.live.read().objects[&(MAX_OBJECT_INDEX - 1)].muted);
}

/// Source bounds missing a side are refused whole: nothing changes.
#[test]
fn source_bounds_need_every_side() {
    let (effects, ctx) = apply(
        osc_contract::CONTROL_SOURCE_BOUNDS,
        vec![OscType::Int(1), OscType::Float(0.0)],
    );
    assert!(effects.rejected.is_some());
    assert_eq!(
        ctx.renderer.live.read().source_bounds,
        renderer::live_params::SourceBounds::default()
    );
}

/// A delay in the same patch as a mute is a setting: the patch dirties.
#[test]
fn a_delay_next_to_a_mute_still_waits_for_save() {
    let (effects, _) = apply(
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        vec![OscType::String(
            r#"{"speakerEdits":[{"id":0,"muted":true,"delayMs":2.5}]}"#.into(),
        )],
    );
    assert!(effects.mark_dirty);
}

/// A correction filter is a saved speaker setting applied live: the
/// layout keeps the path for Save, the live filters follow it, `null`
/// removes it, and moving the speaker carries its filter along.
#[test]
fn a_correction_filter_follows_its_speaker() {
    use renderer::output_correction::FilterSource;
    let (effects, ctx) = apply(
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        vec![OscType::String(
            r#"{"speakerEdits":[{"id":1,"correctionFilter":"/f/one.wav"}]}"#.into(),
        )],
    );
    assert!(effects.mark_dirty);
    assert_eq!(
        ctx.renderer.editable_layout().speakers[1]
            .correction_filter
            .as_deref(),
        Some("/f/one.wav")
    );
    let one = Some(FilterSource::File("/f/one.wav".into()));
    assert_eq!(
        ctx.renderer.live.read().output_filters.source(1),
        one.as_ref()
    );

    let send = |addr: &str, json: &str| {
        let msg = OscMessage {
            addr: addr.to_string(),
            args: vec![OscType::String(json.into())],
        };
        apply_simple_osc_control(&msg, &ctx).expect("handled")
    };
    send(
        osc_contract::CONTROL_CONFIG_LAYOUT,
        r#"{"moveSpeaker":{"from":1,"to":0}}"#,
    );
    let live = ctx.renderer.live.read().output_filters.clone();
    assert_eq!((live.source(0), live.source(1)), (one.as_ref(), None));

    send(
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        r#"{"speakerEdits":[{"id":0,"correctionFilter":null}]}"#,
    );
    assert!(!ctx.renderer.live.read().output_filters.any());
    assert_eq!(
        ctx.renderer.editable_layout().speakers[0].correction_filter,
        None
    );
}

/// An inline filter (a measurement client's upload, not saved yet) is
/// laid over the layout by speaker name: layout edits rebuild the live
/// filters from the layout, and must carry it with its speaker through
/// a move, a removal of another speaker and a whole-layout replacement,
/// never silently fall back to the file. Choosing a file for that
/// speaker, or none, replaces it, but only for a client that shows it.
#[test]
fn an_inline_filter_follows_its_speaker_through_layout_edits() {
    use renderer::output_correction::{FilterSamples, FilterSource};
    let ctx = RuntimeControlContext::new(crate::test_support::fixture_control());
    let send = |addr: &str, json: &str| {
        let msg = OscMessage {
            addr: addr.to_string(),
            args: vec![OscType::String(json.into())],
        };
        apply_simple_osc_control(&msg, &ctx).expect("handled")
    };
    let names: Vec<String> = ctx
        .renderer
        .editable_layout()
        .speakers
        .iter()
        .map(|s| s.name.clone())
        .collect();
    // Speaker 2 names a file, and has a measured inline filter over it.
    send(
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        r#"{"speakerEdits":[{"id":2,"correctionFilter":"/f/two.wav"}]}"#,
    );
    let samples =
        std::sync::Arc::new(FilterSamples::new(48_000, vec![0.5, 0.25, 0.125], 48_000).unwrap());
    {
        let mut live = ctx.renderer.live.write();
        let mut inline = (*live.inline_filters).clone();
        inline.insert(names[2].clone(), std::sync::Arc::clone(&samples));
        live.inline_filters = std::sync::Arc::new(inline);
    }
    refresh_output_filters(&ctx.renderer);
    let inline = Some(FilterSource::Samples(std::sync::Arc::clone(&samples)));
    let at = |index: usize| {
        ctx.renderer
            .live
            .read()
            .output_filters
            .source(index)
            .cloned()
    };
    assert_eq!(at(2), inline);

    send(
        osc_contract::CONTROL_CONFIG_LAYOUT,
        r#"{"moveSpeaker":{"from":2,"to":0}}"#,
    );
    assert_eq!((at(0), at(2)), (inline.clone(), None));
    send(
        osc_contract::CONTROL_CONFIG_LAYOUT,
        r#"{"removeSpeaker":1}"#,
    );
    assert_eq!(at(0), inline);

    // A wholesale replacement (the Studio's layout editor) keeps it on
    // the speaker of the same name, wherever it lands.
    let replaced = format!(
        r#"{{"replaceLayout":{{"speakers":[{{"name":"Other","azimuth":30}},{{"name":"{}","azimuth":-30,"correctionFilter":"/f/two.wav"}}]}}}}"#,
        names[2]
    );
    send(osc_contract::CONTROL_CONFIG_LAYOUT, &replaced);
    assert_eq!((at(0), at(1)), (None, inline.clone()));

    // A client that shows the file, or an earlier measurement (the same taps
    // at another rate too), does not know what it would erase: refused, and
    // told the state again.
    let edit = |file: &str, hash: u64, rate: u32| {
        format!(
            r#"{{"speakerEdits":[{{"id":1,"correctionFilter":{file},"replacesMeasured":{{"hash":"{hash:016x}","sourceRate":{rate}}}}}]}}"#
        )
    };
    for stale in [
        r#"{"speakerEdits":[{"id":1,"correctionFilter":null}]}"#.to_owned(),
        r#"{"speakerEdits":[{"id":1,"correctionFilter":"/f/new.wav"}]}"#.to_owned(),
        edit("null", samples.hash ^ 1, 48_000),
        edit("null", samples.hash, 44_100),
    ] {
        let effects = send(osc_contract::CONTROL_CONFIG_SPEAKERS, &stale);
        let reason = effects.not_applied.expect("refused");
        assert!(reason.contains("not saved"), "{reason}");
        assert!(effects.publish_only && !effects.mark_dirty, "{stale}");
        assert_eq!(at(1), inline, "{stale}");
        assert_eq!(
            ctx.renderer.editable_layout().speakers[1]
                .correction_filter
                .as_deref(),
            Some("/f/two.wav"),
            "{stale}"
        );
    }

    // A file chosen for the speaker (even the one it already names)
    // replaces the unsaved inline filter it was chosen over.
    let effects = send(
        osc_contract::CONTROL_CONFIG_SPEAKERS,
        &edit(r#""/f/two.wav""#, samples.hash, 48_000),
    );
    assert!(effects.mark_dirty && effects.not_applied.is_none());
    assert_eq!(at(1), Some(FilterSource::File("/f/two.wav".into())));
    assert!(ctx.renderer.live.read().inline_filters.is_empty());
}

/// A replaced layout seeds the live output gains from the speakers it
/// carries, as a boot does.
#[test]
fn a_replaced_layout_seeds_its_speaker_gains() {
    let (_, ctx) = apply(
        osc_contract::CONTROL_CONFIG_LAYOUT,
        vec![OscType::String(
            r#"{"replaceLayout":{"speakers":[{"name":"L","azimuth":30,"gainDb":-6},{"name":"R","azimuth":-30}]}}"#
                .into(),
        )],
    );
    let live = ctx.renderer.live.read();
    assert!((live.speakers[&0].gain - 0.501).abs() < 1e-3);
    assert!(!live.speakers.contains_key(&1), "unity needs no entry");
}
