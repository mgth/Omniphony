//! Poll near the next audio cycle without making a realtime callback
//! wake a competing thread. Timestamps are on the reference clock.
//! The ceiling is also the old polling interval, so a stopped clock or
//! a change of quantum cannot leave the host waiting a whole long cycle.

use std::time::{Duration, Instant};

const CATCH_UP_S: f64 = 0.003;

/// Keep at least two demands so a small target cannot stall playback.
/// With short cycles, cover one read (including lookahead) plus the
/// scheduler catch-up window. This limits how much the producer queues,
/// never how long the device must wait before starting.
pub(super) fn paced_level(target_frames: usize, demand: f64, rate: u32, after_gap: bool) -> usize {
    if demand <= 0.0 {
        return target_frames.max(1);
    }
    // A real underrun means the initial window was insufficient. Keep
    // one extra window for this device epoch, never one per underrun.
    // Initial silence is not an underrun.
    let window = if after_gap {
        2.0 * CATCH_UP_S
    } else {
        CATCH_UP_S
    };
    let reserve = demand.max(f64::from(rate) * window);
    // One extra frame for a fractional read position.
    target_frames.max(((demand + reserve).ceil() as usize).saturating_add(1))
}

/// Before the first timestamp, briefly cover short periods too.
/// An idle graph goes back to its normal polling interval.
pub(super) fn initial_cap(next_s: f64, started: Instant, cap: Duration) -> Duration {
    if next_s == 0.0 && started.elapsed() < Duration::from_millis(32) {
        cap.min(Duration::from_micros(500))
    } else {
        cap
    }
}

/// A full ring with four demands in reserve can cover two reads and
/// still have two demands left. Preserve the catch-up reserve when
/// deferring the refill by a cycle. Only group short cycles
/// that fit inside the existing wait budget. Demand is a high-water mark
/// in source frames, including the resampler's lookahead.
pub(super) fn refill_hint(
    next_s: f64,
    now_s: f64,
    level: usize,
    demand: f64,
    lookahead: f64,
    rate: u32,
    after_gap: bool,
) -> f64 {
    let period = (demand - lookahead) / f64::from(rate);
    if next_s > now_s
        && level as f64 > 4.0 * demand
        && period > 0.0
        && period <= 0.00095
        && level as f64 >= paced_level(0, demand, rate, after_gap) as f64 + (demand - lookahead)
    {
        next_s + period
    } else {
        next_s
    }
}

/// On Linux the reference clock is CLOCK_MONOTONIC. If the thread is
/// descheduled between reading the clock and entering the kernel, that
/// time already counts towards the wait.
pub(super) fn sleep(next_s: f64, now_s: f64, cap: Duration) {
    let wait = delay(next_s, now_s, cap);
    #[cfg(target_os = "linux")]
    if let Ok(until) = Duration::try_from_secs_f64(now_s + wait.as_secs_f64())
        && let Ok(seconds) = libc::time_t::try_from(until.as_secs())
    {
        let ts = libc::timespec {
            tv_sec: seconds,
            tv_nsec: until.subsec_nanos() as _,
        };
        // SAFETY: ts is initialized and lives throughout the call. Absolute
        // sleeps do not need a remaining-time buffer.
        let result = unsafe {
            libc::clock_nanosleep(
                libc::CLOCK_MONOTONIC,
                libc::TIMER_ABSTIME,
                &ts,
                std::ptr::null_mut(),
            )
        };
        if result == 0 || result == libc::EINTR {
            // A signal also returns control to the caller to recheck work.
            return;
        }
    }
    std::thread::sleep(wait);
}

/// Give the callback time to publish. During a short scheduler stall
/// the graph can catch up with back-to-back reads. Keep checking
/// promptly for 3 ms, then back off if the clock has stopped.
pub(super) fn delay(next_s: f64, now_s: f64, ceiling: Duration) -> Duration {
    const MARGIN: f64 = 50e-6;
    let ahead = next_s - now_s;
    if next_s <= 0.0 || !ahead.is_finite() {
        return ceiling;
    }
    let wait = if ahead > 0.0 {
        ahead + MARGIN
    } else {
        ((-ahead - CATCH_UP_S) * 0.5).max(MARGIN)
    };
    Duration::from_secs_f64(wait.min(ceiling.as_secs_f64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_paced_reads_cover_the_catch_up_window_in_source_frames() {
        assert_eq!(paced_level(0, 0.0, 48_000, false), 1);
        assert_eq!(paced_level(0, 72.0, 48_000, false), 217);
        assert_eq!(paced_level(0, 72.0, 48_000, true), 361);
        assert_eq!(paced_level(480, 72.0, 48_000, true), 480);
        assert_eq!(paced_level(0, 544.0, 48_000, true), 1089);
        assert_eq!(paced_level(0, 72.25, 48_000, false), 218);
        assert_eq!(paced_level(0, 144.0, 48_000, false), 289);
        assert_eq!(paced_level(0, 144.0, 96_000, false), 433);
        assert_eq!(paced_level(480, 72.0, 48_000, false), 480);
    }

    #[test]
    fn only_a_full_reserve_can_cover_an_extra_short_cycle() {
        let hint = |now, level, demand| refill_hint(1.0, now, level, demand, 32.0, 48_000, false);
        assert_eq!(hint(0.999, 480, 72.0), 1.0 + 40.0 / 48_000.0);
        assert_eq!(refill_hint(1.0, 0.999, 361, 72.0, 32.0, 48_000, true), 1.0);
        assert_eq!(hint(0.999, 193, 48.0), 1.0);
        assert_eq!(hint(0.999, 209, 48.0), 1.0 + 16.0 / 48_000.0);
        assert_eq!(hint(0.999, 288, 72.0), 1.0);
        assert_eq!(hint(0.999, 145, 72.0), 1.0);
        assert_eq!(hint(1.001, 480, 72.0), 1.0);
        assert_eq!(hint(0.999, 480, 0.0), 1.0);
        assert_eq!(hint(0.999, 2048, 160.0), 1.0);
    }

    #[test]
    fn wait_is_bounded_even_across_a_stopped_or_invalid_clock() {
        let cap = Duration::from_millis(2);
        for next in [0.0, 0.1, 2.0, f64::NAN, f64::INFINITY] {
            assert_eq!(delay(next, 1.0, cap), cap);
        }
        assert_eq!(delay(1.0005, 1.0, cap), Duration::from_micros(550));
        assert_eq!(delay(1.0, 1.0, cap), Duration::from_micros(50));
        assert_eq!(delay(0.998, 1.0, cap), Duration::from_micros(50));
        assert_eq!(delay(0.996, 1.0, cap), Duration::from_micros(500));
        assert_eq!(delay(0.992, 1.0, cap), cap);
    }
}
