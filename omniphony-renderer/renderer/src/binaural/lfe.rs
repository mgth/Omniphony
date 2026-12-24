//! The LFE in headphones: its level and its band (#891).
//!
//! A bed routed to a `spatialize: false` speaker (the LFE) skips the HRTF:
//! sub-bass carries no usable direction, so it is fed to both ears alike,
//! dry (#156). What this module settles is how loud and over which band.
//!
//! **Level.** On loudspeakers the engine sends the LFE out at unity, and the
//! +10 dB in-band gain the LFE channel is mixed for is added after it, by the
//! subwoofer's calibration or the receiver's bass management. Over
//! headphones nothing comes after the engine, so the binaural stage applies
//! it itself: each ear gets the LFE [`DEFAULT_GAIN_DB`] above the level a
//! main channel's bass reaches that ear with. The reference is the set's own
//! bass ([`super::hrir::HrirSet::bass_gain`]), so the balance holds whatever
//! the HRIR set and its diffuse-field equalisation; a BRIR set's mains carry
//! their measured room's bass, and its LFE is referenced to unity, the
//! engine's scale for a loudspeaker's direct sound. The level is the live
//! option `binaural_lfe_gain_db`.
//!
//! **Band.** A subwoofer plays the LFE through a low-pass, so whatever the
//! channel carries above its band is not heard. The direct feed is
//! low-passed the same way, at [`LOWPASS_HZ`] (4th-order Linkwitz-Riley),
//! before the gain: the +10 dB is the LFE band's, not a boost of whatever
//! leaked into the channel above it.

use crate::dsp::iir::{Biquad, BiquadCoeffs};

/// The LFE's in-band level over a main channel's bass, in each ear: the
/// +10 dB the channel is recorded 10 dB down for.
pub const DEFAULT_GAIN_DB: f32 = 10.0;

/// Corner of the LFE feed's low-pass: the top of the LFE band.
pub const LOWPASS_HZ: f32 = 120.0;

/// How long the low-pass keeps ringing once its input stops, in seconds: a
/// channel going silent runs that much silence through it, so it holds
/// nothing to replay when the channel comes back. A 4th-order Butterworth
/// response at 120 Hz has decayed past -140 dB well within it.
const SETTLE_S: f32 = 0.05;

/// Samples of silence a muted LFE feed still runs through its filter.
pub fn settle_samples(sample_rate: u32) -> u32 {
    (SETTLE_S * sample_rate as f32).ceil() as u32
}

/// The LFE feed's low-pass: two 2nd-order Butterworth sections at
/// [`LOWPASS_HZ`], a 4th-order Linkwitz-Riley (-6 dB at the corner, the
/// same corner a bass-managed subwoofer meets the mains at).
#[derive(Clone, Copy)]
pub struct LfeFilter {
    sections: [Biquad; 2],
}

impl LfeFilter {
    pub fn new(sample_rate: u32) -> Self {
        let section = Biquad::new(BiquadCoeffs::butterworth2_lp(LOWPASS_HZ, sample_rate));
        Self {
            sections: [section; 2],
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.sections[0].process(x);
        self.sections[1].process(y)
    }

    /// Back to rest, keeping the design.
    pub fn reset(&mut self) {
        for s in &mut self.sections {
            s.reset();
        }
    }
}

/// The live LFE level as a linear factor, recomputed only when the dB value
/// changes (no `powf` per frame).
#[derive(Clone, Copy)]
pub struct LfeGain {
    db: f32,
    linear: f32,
}

impl Default for LfeGain {
    fn default() -> Self {
        Self {
            db: DEFAULT_GAIN_DB,
            linear: db_to_linear(DEFAULT_GAIN_DB),
        }
    }
}

impl LfeGain {
    /// Follow the live option; a non-finite value keeps the last one.
    #[inline]
    pub fn set_db(&mut self, db: f32) {
        if db.to_bits() != self.db.to_bits() && db.is_finite() {
            self.db = db;
            self.linear = db_to_linear(db);
        }
    }

    #[inline]
    pub fn linear(&self) -> f32 {
        self.linear
    }
}

fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// The low-pass's response at `hz`, in dB: a Linkwitz-Riley's
/// `-20·log10(1 + (f/fc)⁴)` (-0.5 dB at 60 Hz, -6 dB at the corner).
#[cfg(test)]
pub(crate) fn lowpass_response_db(hz: f64) -> f64 {
    -20.0 * (1.0 + (hz / LOWPASS_HZ as f64).powi(4)).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Steady-state gain of the filter at `hz` (a long sine, the last
    /// periods' peak).
    fn gain_at(hz: f32) -> f32 {
        let fs = 48_000u32;
        let mut f = LfeFilter::new(fs);
        let n = fs as usize; // one second
        let mut peak = 0.0f32;
        for i in 0..n {
            let x = (std::f32::consts::TAU * hz * i as f32 / fs as f32).sin();
            let y = f.process(x);
            if i > n / 2 {
                peak = peak.max(y.abs());
            }
        }
        peak
    }

    #[test]
    fn the_filter_passes_the_lfe_band_and_cuts_above_it() {
        let db = |g: f32| 20.0 * g.log10();
        for hz in [20.0, 30.0, 60.0, 90.0, LOWPASS_HZ] {
            let got = db(gain_at(hz));
            let want = lowpass_response_db(hz as f64) as f32;
            assert!(
                (got - want).abs() < 0.1,
                "{hz} Hz: {got} dB, {want} expected"
            );
        }
        // Linkwitz-Riley: -6 dB at the corner.
        assert!((lowpass_response_db(LOWPASS_HZ as f64) + 6.02).abs() < 0.01);
        // An octave and two above: -24 dB/octave far from the corner.
        assert!(db(gain_at(480.0)) < -40.0, "{}", db(gain_at(480.0)));
    }

    #[test]
    fn the_gain_follows_the_option_and_ignores_nonsense() {
        let mut g = LfeGain::default();
        assert!((g.linear() - 10f32.sqrt()).abs() < 1e-5);
        g.set_db(0.0);
        assert_eq!(g.linear(), 1.0);
        g.set_db(f32::NAN);
        assert_eq!(g.linear(), 1.0);
        g.set_db(-6.0);
        assert!((g.linear() - 0.501_187).abs() < 1e-5);
    }
}
