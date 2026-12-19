use super::*;

/// A master gain is taken up to +12 dB, and refused past it, negative or
/// not a number; a refused value leaves the gain as it was.
#[test]
fn the_master_gain_is_bounded() {
    let control = crate::test_support::fixture_control();
    assert_eq!(set_master_gain(&control, 0.5), Some(0.5));
    assert_eq!(
        set_master_gain(&control, MAX_LINEAR_GAIN),
        Some(MAX_LINEAR_GAIN)
    );
    for refused in [
        MAX_LINEAR_GAIN + 0.01,
        1000.0,
        -0.1,
        f32::NAN,
        f32::INFINITY,
    ] {
        assert_eq!(set_master_gain(&control, refused), None, "{refused}");
    }
    assert_eq!(control.live.read().master_gain, MAX_LINEAR_GAIN);
}
