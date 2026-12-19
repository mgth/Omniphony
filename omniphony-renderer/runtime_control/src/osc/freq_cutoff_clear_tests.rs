use super::*;

fn speaker_patch(json: &str) -> LayoutSpeakerPatch {
    serde_json::from_str(json).expect("valid LayoutSpeakerPatch")
}

/// The editor sends `freqLow: null` to remove a cutoff; an unrelated edit
/// omits the field entirely. These must be distinguishable, which plain
/// `Option<Option<f32>>` + `#[serde(default)]` was not (`null` collapsed to
/// the outer `None`, so a clear was silently dropped).
#[test]
fn double_option_distinguishes_absent_null_and_value() {
    // Absent → leave untouched.
    assert_eq!(speaker_patch(r#"{"id":0}"#).freq_low, None);
    // Explicit null → clear the cutoff.
    assert_eq!(
        speaker_patch(r#"{"id":0,"freqLow":null}"#).freq_low,
        Some(None)
    );
    // A value → set the cutoff.
    assert_eq!(
        speaker_patch(r#"{"id":0,"freqLow":80.0}"#).freq_low,
        Some(Some(80.0))
    );
    // freq_high follows the same rule.
    assert_eq!(
        speaker_patch(r#"{"id":0,"freqHigh":null}"#).freq_high,
        Some(None)
    );
}

#[test]
fn explicit_null_clears_an_existing_cutoff() {
    let mut speaker =
        renderer::speaker_layout::Speaker::from_polar("FL", 30.0, 0.0, 1.0, true, 0.0)
            .with_freq_low(120.0)
            .with_freq_high(18_000.0);
    assert_eq!(speaker.freq_low, Some(120.0));

    let changed =
        apply_layout_speaker_patch(&mut speaker, &speaker_patch(r#"{"id":0,"freqLow":null}"#));
    assert!(changed, "clearing a set cutoff is a change");
    assert_eq!(
        speaker.freq_low, None,
        "explicit null must blank the cutoff"
    );
    // freq_high was absent from the patch → left untouched.
    assert_eq!(speaker.freq_high, Some(18_000.0));
}

#[test]
fn absent_cutoff_field_leaves_value_untouched() {
    let mut speaker =
        renderer::speaker_layout::Speaker::from_polar("FL", 30.0, 0.0, 1.0, true, 0.0)
            .with_freq_low(120.0);
    apply_layout_speaker_patch(
        &mut speaker,
        &speaker_patch(r#"{"id":0,"spatialize":true}"#),
    );
    assert_eq!(speaker.freq_low, Some(120.0));
}

/// Every OSC numeric tag must reach the same value.
///
/// The sender picks the tag: Studio sends `f`, a scripted client sends `i`,
/// most Python bindings turn `1.0` into `d`. Before these parsers agreed,
/// which of those a control accepted depended on the address you sent it
/// to, and the ones it did not accept were dropped without a word.
#[test]
fn every_numeric_tag_parses_to_the_same_value() {
    let tags = [
        OscType::Int(3),
        OscType::Long(3),
        OscType::Float(3.0),
        OscType::Double(3.0),
    ];
    for tag in &tags {
        assert_eq!(parse_f32_arg(Some(tag)), Some(3.0), "{tag:?}");
        assert_eq!(parse_positive_f32_arg(Some(tag)), Some(3.0), "{tag:?}");
        assert_eq!(parse_nonnegative_f32_arg(Some(tag)), Some(3.0), "{tag:?}");
        assert_eq!(parse_positive_u32_arg(Some(tag)), Some(3), "{tag:?}");
        assert_eq!(parse_nonnegative_u32_arg(Some(tag)), Some(3), "{tag:?}");
        assert_eq!(parse_bool_arg(Some(tag)), Some(true), "{tag:?}");
    }
}

/// A `T`/`F` argument is the natural way to send a toggle, and it used to
/// work on some addresses and be silently ignored on others.
#[test]
fn bool_tags_and_numbers_both_read_as_booleans() {
    assert_eq!(parse_bool_arg(Some(&OscType::Bool(true))), Some(true));
    assert_eq!(parse_bool_arg(Some(&OscType::Bool(false))), Some(false));
    for zero in [
        OscType::Int(0),
        OscType::Long(0),
        OscType::Float(0.0),
        OscType::Double(0.0),
    ] {
        assert_eq!(parse_bool_arg(Some(&zero)), Some(false), "{zero:?}");
    }
    assert_eq!(parse_bool_arg(Some(&OscType::Float(-1.0))), Some(true));
}

/// Widening must not have swallowed the sign filters.
#[test]
fn sign_filters_still_reject_out_of_range_values() {
    for negative in [OscType::Int(-1), OscType::Double(-0.5)] {
        assert_eq!(
            parse_positive_u32_arg(Some(&negative)),
            None,
            "{negative:?}"
        );
        assert_eq!(
            parse_positive_f32_arg(Some(&negative)),
            None,
            "{negative:?}"
        );
        assert_eq!(
            parse_nonnegative_u32_arg(Some(&negative)),
            None,
            "{negative:?}"
        );
    }
    assert_eq!(parse_positive_u32_arg(Some(&OscType::Int(0))), None);
    assert_eq!(parse_nonnegative_u32_arg(Some(&OscType::Int(0))), Some(0));
    // NaN is not a value any of these should accept.
    assert_eq!(
        parse_positive_f32_arg(Some(&OscType::Float(f32::NAN))),
        None
    );
    assert_eq!(
        parse_nonnegative_f32_arg(Some(&OscType::Float(f32::NAN))),
        None
    );
}

/// Widening the numeric tags must not turn non-numbers into numbers.
#[test]
fn non_numeric_arguments_are_still_rejected() {
    for junk in [
        OscType::String("7".to_string()),
        OscType::Blob(vec![1, 2, 3]),
        OscType::Nil,
        OscType::Char('7'),
    ] {
        assert_eq!(parse_f32_arg(Some(&junk)), None, "{junk:?}");
        assert_eq!(parse_bool_arg(Some(&junk)), None, "{junk:?}");
        assert_eq!(parse_positive_u32_arg(Some(&junk)), None, "{junk:?}");
    }
    assert_eq!(parse_f32_arg(None), None);
    assert_eq!(parse_bool_arg(None), None);
}
