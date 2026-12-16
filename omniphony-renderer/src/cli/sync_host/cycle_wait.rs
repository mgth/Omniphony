//! Poll near the next audio cycle without making a realtime callback
//! wake a competing thread. Timestamps are on the reference clock.
//! The ceiling is also the old polling interval, so a stopped clock or
//! a change of quantum cannot leave the host waiting a whole long cycle.

use std::time::Duration;

/// Give the callback time to publish. If it is late, back off between
/// checks and fall back to the idle interval when the clock stops.
pub(super) fn delay(next_s: f64, now_s: f64, ceiling: Duration) -> Duration {
    const MARGIN: f64 = 50e-6;
    let ahead = next_s - now_s;
    if next_s <= 0.0 || !ahead.is_finite() {
        return ceiling;
    }
    let wait = if ahead > 0.0 {
        ahead + MARGIN
    } else {
        (-ahead * 0.5).max(MARGIN)
    };
    Duration::from_secs_f64(wait.min(ceiling.as_secs_f64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_is_bounded_even_across_a_stopped_or_invalid_clock() {
        let cap = Duration::from_millis(2);
        for next in [0.0, 0.1, 2.0, f64::NAN, f64::INFINITY] {
            assert_eq!(delay(next, 1.0, cap), cap);
        }
        assert_eq!(delay(1.0005, 1.0, cap), Duration::from_micros(550));
        assert_eq!(delay(1.0, 1.0, cap), Duration::from_micros(50));
        assert_eq!(delay(0.999, 1.0, cap), Duration::from_micros(500));
    }
}
