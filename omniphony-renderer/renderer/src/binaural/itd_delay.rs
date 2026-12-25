//! Band-limited fractional delay for the interaural time difference.
//!
//! The ITD is a fraction of a sample almost everywhere: `(r/c)·(λ + sin λ)`
//! lands between two samples for every direction off the median plane. Read
//! with linear interpolation, as the speaker path's
//! [`DelayLine`](crate::delay_line::DelayLine) does, a fractional delay `f`
//! is the filter `(1 − f) + f·z⁻¹`, a low-pass whose loss at half a sample is
//! −1.2 dB at 8 kHz, −2 dB at 10 kHz and −6 dB at 16 kHz (48 kHz). On the ITD
//! line that filter sits on the shadowed ear only, so it widened the
//! high-frequency interaural level difference by up to 4 dB above 10 kHz,
//! by an amount that changed with the direction (it follows the fractional
//! part of the ITD) — the same for every HRTF set, since it is not in the
//! data (issue #891).
//!
//! This line reads the fraction through a Kaiser-windowed sinc of
//! [`TAPS`] taps instead, flat within 0.1 dB up to 18 kHz at 48 kHz for any
//! fraction. The kernel is centred [`LOOKAHEAD`] samples late, so both ears
//! carry that much extra delay: the interaural difference is what the ITD
//! asks for, and the [`LOOKAHEAD`] samples (about 0.1 ms at 48 kHz) are part
//! of the binaural path's latency
//! ([`super::BinauralRenderer::latency_samples`]). An integer delay — the
//! near ear, whose ITD is zero, and every source in the median plane — reads
//! one sample with no arithmetic, exactly as before.
//!
//! The kernels are tabulated once per process at [`PHASES`] fractions, and
//! the fraction in between is read by blending the two neighbouring kernels
//! linearly. The output is then continuous in the delay: a delay that differs
//! by a rounding error (the ITD's `sin` is not bit-identical across platforms'
//! libm) gives an output that differs by a rounding error, where snapping to
//! the nearest kernel jumped a whole 1/256 sample when it fell on the other
//! side of a boundary.

use std::sync::OnceLock;

/// Taps of the interpolation kernel.
pub const TAPS: usize = 12;
/// Samples the kernel's centre lies behind its newest tap at a fraction of
/// zero: the extra delay this line adds to both ears.
pub const LOOKAHEAD: usize = TAPS / 2 - 1;
/// Fractions tabulated per sample.
const PHASES: usize = 256;
/// Kaiser window shape: ±0.1 dB to 18 kHz at 48 kHz with 12 taps.
const KAISER_BETA: f64 = 5.0;
/// Maximum ramp speed of the delay, in samples per sample — the same as the
/// speaker path's delay line, so a moving source glides the same way.
const RAMP_RATE: f32 = 1.0;

/// `PHASES + 1` kernels of `TAPS` taps, row `p` for a fraction `p / PHASES`
/// (the last row is the next whole sample), taps oldest-to-newest reversed:
/// `row[j]` weighs the input `j` samples behind the integer read position.
fn kernels() -> &'static [[f32; TAPS]] {
    static TABLE: OnceLock<Vec<[f32; TAPS]>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let i0 = |x: f64| {
            // Modified Bessel function of the first kind, order 0 (series).
            let mut sum = 1.0;
            let mut term = 1.0;
            let q = x * x / 4.0;
            for k in 1..64 {
                term *= q / (k * k) as f64;
                sum += term;
                if term < 1e-12 * sum {
                    break;
                }
            }
            sum
        };
        let half = TAPS as f64 / 2.0;
        (0..=PHASES)
            .map(|p| {
                let frac = p as f64 / PHASES as f64;
                let mut row = [0.0f64; TAPS];
                for (j, w) in row.iter_mut().enumerate() {
                    let x = j as f64 - (LOOKAHEAD as f64 + frac);
                    let sinc = if x.abs() < 1e-12 {
                        1.0
                    } else {
                        (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
                    };
                    let r = (x / half).clamp(-1.0, 1.0);
                    *w = sinc * i0(KAISER_BETA * (1.0 - r * r).sqrt()) / i0(KAISER_BETA);
                }
                // Unity at DC for every fraction: a moving source must not
                // ripple in level as its delay sweeps.
                let sum: f64 = row.iter().sum();
                row.map(|w| (w / sum) as f32)
            })
            .collect()
    })
}

/// A per-ear ITD line: a ring of recent input read `delay + LOOKAHEAD`
/// samples back through a windowed-sinc interpolator. The delay ramps toward
/// its target at [`RAMP_RATE`], like the speaker path's delay line.
pub struct ItdDelay {
    /// Two copies of a power-of-two ring. The second lets a whole run
    /// read contiguous windows across the wrap.
    ring: Vec<f32>,
    mask: usize,
    /// Slot the next input goes to.
    write: usize,
    /// Delay in samples applied to the current sample (excluding
    /// [`LOOKAHEAD`]).
    current: f32,
    target: f32,
    /// Largest delay accepted, in samples.
    max: f32,
    table: &'static [[f32; TAPS]],
}

impl ItdDelay {
    /// A line holding up to `max_delay_samples` of ITD.
    pub fn new(max_delay_samples: usize) -> Self {
        let size = (max_delay_samples + TAPS + 2).next_power_of_two();
        Self {
            ring: vec![0.0; 2 * size],
            mask: size - 1,
            write: 0,
            current: 0.0,
            target: 0.0,
            max: max_delay_samples as f32,
            table: kernels(),
        }
    }

    /// Zero the history in place, keeping the delay and its ramp.
    pub fn clear(&mut self) {
        self.ring.fill(0.0);
    }

    /// Set the target delay (the ITD, without [`LOOKAHEAD`]).
    pub fn set_target_ms(&mut self, delay_ms: f32, sample_rate: u32) {
        self.target = (delay_ms * sample_rate as f32 / 1000.0).clamp(0.0, self.max);
    }

    /// Integer delay, tabulated phase below the fraction and blend
    /// towards the next phase. The last row is the next whole sample.
    #[inline]
    fn read_position(&self) -> (usize, usize, f32) {
        let whole = self.current as usize;
        let pos = (self.current - whole as f32) * PHASES as f32;
        let phase = (pos as usize).min(PHASES - 1);
        let t = pos - phase as f32;
        (whole, phase, t)
    }

    /// Push one input sample and return the delayed output.
    #[inline]
    pub fn process(&mut self, input: f32) -> f32 {
        let mask = self.mask;
        self.ring[self.write] = input;
        self.ring[self.write + mask + 1] = input;

        let delta = self.target - self.current;
        if delta.abs() <= RAMP_RATE {
            self.current = self.target;
        } else {
            self.current += RAMP_RATE * delta.signum();
        }

        let (whole, phase, t) = self.read_position();
        // Newest input the kernel reads: `whole` samples back.
        let newest = self.write.wrapping_sub(whole);
        let out = if phase == 0 && t == 0.0 {
            // Integer delay: the kernel is a unit impulse at LOOKAHEAD.
            self.ring[newest.wrapping_sub(LOOKAHEAD) & mask]
        } else {
            let (lo, hi) = (&self.table[phase], &self.table[phase + 1]);
            let mut acc = 0.0f32;
            for j in 0..TAPS {
                let w = lo[j] + t * (hi[j] - lo[j]);
                acc += w * self.ring[newest.wrapping_sub(j) & mask];
            }
            acc
        };
        self.write = (self.write + 1) & mask;
        out
    }

    /// Delay a run in place. Only the part still slewing needs the
    /// sample-by-sample interpolator. Even a moving source usually reaches
    /// its new target on the first sample.
    pub(super) fn process_block(&mut self, mut buf: &mut [f32]) {
        while !buf.is_empty() {
            if (self.target - self.current).abs() <= RAMP_RATE {
                break;
            }
            buf[0] = self.process(buf[0]);
            buf = &mut buf[1..];
        }
        if buf.is_empty() {
            return;
        }
        self.current = self.target;
        let (whole, phase, t) = self.read_position();
        let integer = phase == 0 && t == 0.0;
        let mut weights = [0.0; TAPS];
        if !integer {
            let (lo, hi) = (&self.table[phase], &self.table[phase + 1]);
            for j in 0..TAPS {
                weights[j] = lo[j] + t * (hi[j] - lo[j]);
            }
        }

        let size = self.mask + 1;
        while !buf.is_empty() {
            let run = buf.len().min(size - self.write);
            let (samples, rest) = buf.split_at_mut(run);
            // Write the upper copy first. A window ends on or before its
            // own input, and can still read the previous lap below it.
            let start = size + self.write;
            self.ring[start..start + run].copy_from_slice(samples);
            let newest = start - whole;
            if integer {
                let read = newest - LOOKAHEAD;
                samples.copy_from_slice(&self.ring[read..read + run]);
            } else {
                let history = &self.ring[newest + 1 - TAPS..newest + run];
                for (y, window) in samples.iter_mut().zip(history.windows(TAPS)) {
                    // Newest first, in exactly the order used by process().
                    let mut acc = 0.0;
                    for j in 0..TAPS {
                        acc += weights[j] * window[TAPS - 1 - j];
                    }
                    *y = acc;
                }
            }
            self.ring.copy_within(start..start + run, self.write);
            self.write = (self.write + run) & self.mask;
            buf = rest;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_match_single_samples_through_ramps_wraps_and_clears() {
        let mut reference = ItdDelay::new(64);
        let mut blocked = ItdDelay::new(64);
        for k in 0..100 {
            let target = [0.0, 64.0, 0.25, 30.9999, 17.4, 17.45, 1.0, 99.0, -1.0][k % 9];
            let n = [0, 1, 2, 40, 127, 128, 129, 301][k % 8];
            for line in [&mut reference, &mut blocked] {
                if k % 17 == 0 {
                    line.clear();
                }
                line.set_target_ms(target / 48.0, 48_000);
            }
            let mut input: Vec<_> = (0..n)
                .map(|i| ((i * 13 + k * 37) % 97) as f32 / 49.0 - 1.0)
                .collect();
            let expected: Vec<_> = input
                .iter()
                .map(|&x| reference.process(x).to_bits())
                .collect();
            blocked.process_block(&mut input);
            for (i, (&x, bits)) in input.iter().zip(expected).enumerate() {
                assert_eq!(x.to_bits(), bits, "block {k}, sample {i}");
            }
            assert_eq!(blocked.current, reference.current);
            assert_eq!(blocked.write, reference.write);
            assert_eq!(blocked.ring, reference.ring);
        }
    }

    /// Magnitude (dB) at `freq` of the impulse response `h` at `rate`.
    fn gain_db(h: &[f32], freq: f32, rate: f32) -> f32 {
        let w = 2.0 * std::f32::consts::PI * freq / rate;
        let (mut re, mut im) = (0.0f32, 0.0f32);
        for (n, &x) in h.iter().enumerate() {
            re += x * (w * n as f32).cos();
            im -= x * (w * n as f32).sin();
        }
        10.0 * (re * re + im * im).log10()
    }

    fn impulse_response(delay_samples: f32) -> Vec<f32> {
        let mut line = ItdDelay::new(64);
        line.set_target_ms(delay_samples * 1000.0 / 48_000.0, 48_000);
        // Let the ramp land before the impulse.
        for _ in 0..128 {
            line.process(0.0);
        }
        (0..96)
            .map(|n| line.process(if n == 0 { 1.0 } else { 0.0 }))
            .collect()
    }

    /// The fraction of the ITD must not filter the shadowed ear: flat within
    /// 0.15 dB to 16 kHz at any fraction, between tabulated ones too. Linear
    /// interpolation lost 6 dB there at half a sample (issue #891).
    #[test]
    fn a_fractional_delay_keeps_the_treble() {
        for frac in [0.1f32, 0.25, 0.5, 0.501_953, 0.75, 0.9] {
            let h = impulse_response(17.0 + frac);
            for f in [1_000.0f32, 5_000.0, 8_000.0, 10_000.0, 16_000.0] {
                let g = gain_db(&h, f, 48_000.0);
                assert!(g.abs() < 0.15, "fraction {frac}, {f} Hz: {g:+.2} dB");
            }
        }
    }

    /// Delay = ITD + LOOKAHEAD, the fraction included: the group delay at
    /// low frequency is where the kernel is centred.
    #[test]
    fn the_delay_is_the_itd_plus_the_lookahead() {
        for d in [0.0f32, 3.0, 17.4, 30.5] {
            let h = impulse_response(d);
            let centroid: f32 = h
                .iter()
                .enumerate()
                .map(|(n, &x)| n as f32 * x)
                .sum::<f32>()
                / h.iter().sum::<f32>();
            assert!(
                (centroid - (d + LOOKAHEAD as f32)).abs() < 0.01,
                "delay {d}: centred at {centroid}"
            );
        }
    }

    /// A delay a rounding error away gives an output a rounding error away,
    /// across a tabulated fraction too: the golden renders must not depend
    /// on which side of a kernel boundary a platform's `sin` lands.
    #[test]
    fn the_output_is_continuous_in_the_delay() {
        // On a tabulated fraction, and halfway between two (where rounding
        // to the nearest kernel switched).
        for step in [3.0f32, 3.5] {
            let boundary = 17.0 + step / PHASES as f32;
            let below = impulse_response(boundary - 1e-5);
            let above = impulse_response(boundary + 1e-5);
            let worst = below
                .iter()
                .zip(&above)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(worst < 1e-3, "jump of {worst} around {boundary}");
        }
    }

    /// An integer delay is a pure shift: one sample, bit for bit.
    #[test]
    fn an_integer_delay_is_exact() {
        let h = impulse_response(12.0);
        for (n, &x) in h.iter().enumerate() {
            let want = if n == 12 + LOOKAHEAD { 1.0 } else { 0.0 };
            assert_eq!(x, want, "sample {n}");
        }
    }
}
