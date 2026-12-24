//! Linear-phase FIR crossover filter bank.
//!
//! Quality-first alternative to [`super::filter::LR4CrossoverBank`] for
//! offline-tolerant playback (film): every band is a symmetric (type I) FIR,
//! so all bands share one constant group delay and the recombined output is a
//! *pure delay* of the input — flat in magnitude AND phase, sample-exact up to
//! f32 rounding. The LR4 bank only achieves magnitude flatness; its allpass
//! cascade rotates phase around every cutoff.
//!
//! Band construction — differences of lowpasses:
//!   LP_k     = Kaiser-windowed sinc lowpass at cutoff k (odd length, linear
//!              phase, delay D = (taps−1)/2, −6 dB at fc like LR4)
//!   Band 0   = LP_0
//!   Band k   = LP_k − LP_{k−1}
//!   Band N−1 = δ_D − LP_{N−2}       (input delayed by D, minus the last LP)
//!
//! The sum telescopes to δ_D exactly: reconstruction is perfect by
//! construction, independent of the window quality. Subtracting from a
//! delayed impulse is only viable because the phases match at every
//! frequency; with the IIR bank the same trick degrades to ~6 dB/oct
//! rejection (see the LR4 module doc), whereas here the complement's
//! stopband rejection equals the lowpass's passband ripple (≈ the design
//! stopband attenuation).
//!
//! Runtime: uniform-partitioned overlap-save convolution from
//! [`crate::partitioned_conv`]. The input is blocked into `BLOCK`-sample
//! hops; one forward FFT per hop is shared by all bands, then each of the N−1
//! lowpasses costs one spectrum multiply-accumulate over the partition delay
//! line plus one inverse FFT. Steady state performs no allocations. Latency
//! is `(taps−1)/2 + BLOCK − 1` samples — constant, reported by
//! [`FirCrossoverBank::latency_samples`] so other signal paths can be
//! delay-compensated against the filtered ones.
//!
//! All of a hop's work lands on the sample that completes it, so channels
//! hopping in step would pile their transforms onto one host block out of
//! `BLOCK / host block`. Each channel's state therefore starts its first hop
//! partly filled ([`FirCrossoverBank::make_state_for_channel`]), which moves
//! where its hops are cut without moving its output: the latency is the same
//! at every phase.

use super::filter::SmallBands;
use crate::partitioned_conv::{ConvolutionPlan, InputHistory, OutputScratch, PartitionedKernel};

/// Internal hop size (samples). Each hop triggers one forward FFT of
/// `2 * BLOCK`; the filter kernels are partitioned into `BLOCK`-sized chunks.
pub(crate) const BLOCK: usize = 1024;

/// Hop phase step between consecutive channels, in samples: ≈ 5 · `BLOCK` / 24.
///
/// Any 24 consecutive channels then sit at least 41 samples apart — more than
/// a 40-sample host block, the shortest the decoders deliver, so each of them
/// completes its hop in a host block of its own — and channel `k + 24` lands
/// 8 samples before channel `k`, so larger counts keep filling the hop evenly
/// (120 channels: 8 samples apart). Odd, so the phases of `BLOCK` consecutive
/// channels are all different.
const PHASE_STEP: usize = 213;

/// Hop phase of a channel: how many samples into a hop its stream starts.
/// A pure function of the index, so a channel hops at the same phase on every
/// run; the spacing of a run of channels depends on their count only, not on
/// where the run starts (objects usually follow a bed).
fn hop_phase(channel: usize) -> usize {
    (channel % BLOCK) * PHASE_STEP % BLOCK
}

/// Design parameters for [`FirCrossoverBank::new`].
#[derive(Clone, Copy)]
pub struct FirCrossoverSpec {
    /// Kaiser stopband attenuation target in dB (also bounds passband ripple).
    pub stopband_atten_db: f32,
    /// Total transition width as a fraction of the lowest cutoff frequency
    /// (the transition band is `fc ± ratio·fc_min/2` around each cutoff).
    /// The lowest cutoff needs the narrowest absolute transition, so it
    /// dictates the shared filter length.
    pub transition_ratio: f32,
    /// Upper bound on the filter length, guarding pathological configs
    /// (e.g. a 1 Hz cutoff would otherwise request millions of taps).
    pub max_taps: usize,
}

impl Default for FirCrossoverSpec {
    fn default() -> Self {
        Self {
            stopband_atten_db: 100.0,
            transition_ratio: 0.5,
            max_taps: 65535,
        }
    }
}

/// Zeroth-order modified Bessel function of the first kind (series expansion,
/// converges quickly for the β range Kaiser designs use).
///
/// Not shared with the two other copies, in `output_correction` and in
/// `audio_rt::resampler`: each computes the terms of the series with other
/// operations, and this one stops earlier (`1e-16` instead of `1e-17`), so the
/// results differ in their last bits.
fn bessel_i0(x: f64) -> f64 {
    let half = x / 2.0;
    let mut sum = 1.0;
    let mut term = 1.0;
    for k in 1..=64 {
        let f = half / k as f64;
        term *= f * f;
        sum += term;
        if term < sum * 1e-16 {
            break;
        }
    }
    sum
}

/// Kaiser window shape parameter for a given stopband attenuation.
fn kaiser_beta(atten_db: f64) -> f64 {
    if atten_db > 50.0 {
        0.1102 * (atten_db - 8.7)
    } else if atten_db >= 21.0 {
        0.5842 * (atten_db - 21.0).powf(0.4) + 0.07886 * (atten_db - 21.0)
    } else {
        0.0
    }
}

/// Kaiser-windowed-sinc linear-phase lowpass, normalized to unity DC gain.
/// `taps` must be odd (type I FIR: symmetric, integer group delay).
fn design_lowpass(fc: f64, sample_rate: f64, taps: usize, beta: f64) -> Vec<f32> {
    debug_assert!(taps % 2 == 1);
    let mid = ((taps - 1) / 2) as f64;
    let wc = 2.0 * std::f64::consts::PI * fc / sample_rate;
    let i0_beta = bessel_i0(beta);
    let mut h = vec![0.0f64; taps];
    for (n, tap) in h.iter_mut().enumerate() {
        let k = n as f64 - mid;
        let sinc = if k == 0.0 {
            wc / std::f64::consts::PI
        } else {
            (wc * k).sin() / (std::f64::consts::PI * k)
        };
        let r = k / mid;
        let window = bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0_beta;
        *tap = sinc * window;
    }
    let dc: f64 = h.iter().sum();
    h.iter().map(|&v| (v / dc) as f32).collect()
}

/// A linear-phase FIR crossover bank for `cutoffs.len() + 1` bands.
///
/// Build once per topology (like [`super::filter::LR4CrossoverBank`]); create
/// one [`FirCrossoverState`] per filtered channel with [`Self::make_state`]
/// and feed samples through [`Self::process_sample`] or
/// [`Self::process_block`].
pub struct FirCrossoverBank {
    /// Number of output bands (= cutoffs + 1). At most 8 (`SmallBands` cap).
    pub num_bands: usize,
    /// Shared odd length of every band kernel.
    taps: usize,
    /// Kernel group delay in samples: `(taps − 1) / 2`.
    kernel_delay: usize,
    /// Kernel partitions per lowpass: `ceil(taps / BLOCK)`.
    partitions: usize,
    /// FFT plans for `BLOCK`-sample partitions, shared by every state.
    plan: ConvolutionPlan,
    /// Partitioned lowpass kernels, one per cutoff.
    lowpasses: Vec<PartitionedKernel>,
    /// Only skip empty history when zero times every bin is zero.
    finite: bool,
}

/// Per-channel streaming state for [`FirCrossoverBank`]. All buffers are
/// allocated up front; processing never allocates.
pub struct FirCrossoverState {
    /// Pending block + overlap-save history + spectrum ring of the input.
    input: InputHistory,
    /// MAC / inverse-FFT scratch shared by the lowpasses.
    scratch: OutputScratch,
    /// Last `kernel_delay` input samples, feeding the top band's delayed-input
    /// term (`δ_D − LP`).
    delay_hist: Vec<f32>,
    /// Number of initialized input spectra, capped at the ring capacity.
    filled: usize,
    /// Current band output blocks, `[band][sample]`, read by `read_idx`.
    out: Vec<Vec<f32>>,
    read_idx: usize,
    /// Zeros the first hop starts with (`0..BLOCK`), see [`hop_phase`]. Kept
    /// so [`Self::reset`] restores the same phase.
    phase: usize,
}

impl FirCrossoverBank {
    /// Create a bank for the given cutoffs (Hz) and sample rate, sizing the
    /// filter from `spec` (Kaiser length estimate for the requested
    /// attenuation and transition width at the lowest cutoff).
    pub fn new(cutoffs: &[f32], sample_rate: u32) -> Self {
        Self::with_spec(cutoffs, sample_rate, FirCrossoverSpec::default())
    }

    /// [`Self::new`] with explicit design parameters.
    pub fn with_spec(cutoffs: &[f32], sample_rate: u32, spec: FirCrossoverSpec) -> Self {
        let nyquist = sample_rate as f64 / 2.0;
        let min_fc = cutoffs
            .iter()
            .fold(f64::INFINITY, |m, &fc| m.min(fc as f64))
            .clamp(1.0, nyquist - 1.0);
        let transition_hz = (spec.transition_ratio as f64 * min_fc).max(1.0);
        let atten = spec.stopband_atten_db as f64;
        // Kaiser length estimate: N ≈ (A − 8) / (2.285 · Δω) + 1.
        let d_omega = 2.0 * std::f64::consts::PI * transition_hz / sample_rate as f64;
        let est = ((atten - 8.0) / (2.285 * d_omega)).ceil() as usize + 1;
        let taps = est.clamp(63, spec.max_taps.max(63)) | 1;
        Self::with_taps(cutoffs, sample_rate, taps, spec.stopband_atten_db)
    }

    /// Create a bank with an explicit kernel length (`taps` is rounded up to
    /// odd). Latency and CPU scale with `taps`; transition width shrinks as
    /// `taps` grows.
    pub fn with_taps(
        cutoffs: &[f32],
        sample_rate: u32,
        taps: usize,
        stopband_atten_db: f32,
    ) -> Self {
        assert!(
            !cutoffs.is_empty(),
            "FIR crossover needs at least one cutoff"
        );
        assert!(
            cutoffs.len() + 1 <= 8,
            "SmallBands supports at most 8 bands"
        );
        debug_assert!(
            cutoffs.windows(2).all(|w| w[0] < w[1]),
            "cutoffs must be sorted ascending"
        );
        let taps = taps.max(63) | 1;
        let nyquist = sample_rate as f64 / 2.0;
        let beta = kaiser_beta(stopband_atten_db as f64);
        let plan = ConvolutionPlan::new(BLOCK);
        let lowpasses: Vec<PartitionedKernel> = cutoffs
            .iter()
            .map(|&fc| {
                let fc = (fc as f64).clamp(1.0, nyquist - 1.0);
                plan.partition(&design_lowpass(fc, sample_rate as f64, taps, beta))
            })
            .collect();

        Self {
            num_bands: cutoffs.len() + 1,
            taps,
            kernel_delay: (taps - 1) / 2,
            partitions: plan.partitions_for(taps),
            plan,
            finite: lowpasses.iter().all(PartitionedKernel::is_finite),
            lowpasses,
        }
    }

    /// Shared kernel length in samples.
    pub fn taps(&self) -> usize {
        self.taps
    }

    /// Total input→output delay in samples: kernel group delay plus block
    /// buffering. Identical for every band; unfiltered signal paths must be
    /// delayed by this amount to stay time-aligned.
    pub fn latency_samples(&self) -> usize {
        self.kernel_delay + self.plan.latency_samples()
    }

    /// Allocate the streaming state for one channel, hopping in phase with
    /// the stream's first sample.
    pub fn make_state(&self) -> FirCrossoverState {
        self.make_state_at_phase(0)
    }

    /// Allocate the streaming state for input channel `channel`, hopping at
    /// that channel's own phase so the channels of a mix do not all complete
    /// a hop on the same sample. The output is the one [`Self::make_state`]
    /// gives up to FFT rounding, at the same latency.
    pub fn make_state_for_channel(&self, channel: usize) -> FirCrossoverState {
        self.make_state_at_phase(hop_phase(channel))
    }

    fn make_state_at_phase(&self, phase: usize) -> FirCrossoverState {
        debug_assert!(phase < BLOCK);
        let mut state = FirCrossoverState {
            input: self.plan.make_input(self.partitions),
            scratch: self.plan.make_scratch(),
            delay_hist: vec![0.0; self.kernel_delay],
            filled: 0,
            out: vec![vec![0.0; BLOCK]; self.num_bands],
            read_idx: 0,
            phase,
        };
        state.enter_phase();
        state
    }

    /// Touch the FFT scratch, input history and band outputs on the
    /// preparation thread. Zeroed allocations can still fault on the first
    /// write. Discard this silent hop and restore the channel's exact phase.
    pub(crate) fn warm_up(&self, state: &mut FirCrossoverState) {
        while !state.input.push(0.0) {}
        self.process_pending(state);
        state.reset();
    }

    /// Split `input` into `num_bands` band samples using the per-channel
    /// `state`. Output lags input by [`Self::latency_samples`] (zeros are
    /// emitted until the pipeline fills).
    pub fn process_sample(&self, input: f32, state: &mut FirCrossoverState) -> SmallBands {
        if state.input.push(input) {
            self.process_pending(state);
        }
        let mut bands = SmallBands::new(self.num_bands);
        for b in 0..self.num_bands {
            bands.set(b, state.out[b][state.read_idx]);
        }
        state.read_idx += 1;
        bands
    }

    /// Split a whole mono block into reusable per-band scratch buffers.
    /// Same contract as [`super::filter::LR4CrossoverBank::process_block`].
    pub fn process_block<F>(
        &self,
        input_len: usize,
        state: &mut FirCrossoverState,
        bands_out: &mut [Vec<f32>],
        mut sample_at: F,
    ) where
        F: FnMut(usize) -> f32,
    {
        debug_assert!(bands_out.len() >= self.num_bands);
        for band in bands_out.iter_mut().take(self.num_bands) {
            band.resize(input_len, 0.0);
        }
        // A completed hop makes the new output available on the very
        // sample that filled it. Copy the preceding run from the old
        // buffers before processing that last sample.
        let mut offset = 0;
        while offset < input_len {
            let before_hop = BLOCK - state.input.pending_len() - 1;
            let len = before_hop.min(input_len - offset);
            let end = offset + len;
            state
                .input
                .extend_pending((offset..end).map(&mut sample_at));
            let read = state.read_idx;
            for (dst, src) in bands_out.iter_mut().zip(&state.out) {
                dst[offset..end].copy_from_slice(&src[read..read + len]);
            }
            state.read_idx += len;
            offset = end;
            if offset < input_len {
                let ready = state.input.push(sample_at(offset));
                debug_assert!(ready);
                self.process_pending(state);
                for (dst, src) in bands_out.iter_mut().zip(&state.out) {
                    dst[offset] = src[0];
                }
                state.read_idx = 1;
                offset += 1;
            }
        }
    }

    /// Consume the pending block: one shared forward FFT, one partitioned
    /// convolution per lowpass, then band outputs by telescoping differences.
    fn process_pending(&self, state: &mut FirCrossoverState) {
        let FirCrossoverState {
            input,
            scratch,
            delay_hist,
            filled,
            out,
            read_idx,
            phase: _,
        } = state;

        // Overlap-save forward transform of [previous block | new block].
        self.plan.analyze(input);
        *filled = (*filled + 1).min(self.partitions);
        let (top, lowpasses) = out.split_last_mut().unwrap();
        for (kernel, lp) in self.lowpasses.iter().zip(lowpasses.iter_mut()) {
            if *filled < self.partitions && self.finite {
                self.plan
                    .synthesize_prefix(input, kernel, *filled, scratch, lp);
            } else {
                self.plan.synthesize(input, kernel, scratch, lp);
            }
        }

        // Delay the input in the top band's buffer. A short delay
        // straddles the previous and current block.
        let block = input.last_block();
        let d = self.kernel_delay;
        if d < BLOCK {
            top[..d].copy_from_slice(delay_hist);
            top[d..].copy_from_slice(&block[..BLOCK - d]);
            delay_hist.copy_from_slice(&block[BLOCK - d..]);
        } else {
            top.copy_from_slice(&delay_hist[..BLOCK]);
            delay_hist.copy_within(BLOCK.., 0);
            delay_hist[d - BLOCK..].copy_from_slice(block);
        }

        // Telescope in place, high to low so the lower band is still
        // its original lowpass when subtracted from the band above.
        for b in (1..out.len()).rev() {
            let (lower, upper) = out.split_at_mut(b);
            for (sample, &low) in upper[0].iter_mut().zip(&lower[b - 1]) {
                *sample -= low;
            }
        }

        *read_idx = 0;
    }
}

impl FirCrossoverBank {
    /// Was `state` allocated by [`Self::make_state`] on a bank of this exact
    /// shape? Used to invalidate per-channel states when the bank is rebuilt.
    pub(crate) fn state_compatible(&self, state: &FirCrossoverState) -> bool {
        state.input.capacity() == self.partitions
            && state.delay_hist.len() == self.kernel_delay
            && state.out.len() == self.num_bands
    }
}

impl FirCrossoverState {
    /// Zero all filter memory in place (no reallocation), so a new signal
    /// never splices into the previous one's tail.
    pub fn reset(&mut self) {
        self.input.reset();
        self.filled = 0;
        self.delay_hist.fill(0.0);
        for band in &mut self.out {
            band.fill(0.0);
        }
        self.read_idx = 0;
        self.enter_phase();
    }

    /// Start the empty first hop `phase` samples in, as if that much silence
    /// had already been pushed. The hop then completes `phase` samples early
    /// and its output block starts `phase` samples before the stream does, so
    /// the two shifts cancel: the first input sample still comes out
    /// `latency_samples()` later.
    fn enter_phase(&mut self) {
        debug_assert_eq!(self.input.pending_len(), 0);
        for _ in 0..self.phase {
            self.input.push(0.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic full-band test signal in [−1, 1] (LCG; no rand dep).
    fn noise(len: usize) -> Vec<f32> {
        let mut s = 0x1234_5678u32;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 8) as f32 / (1 << 24) as f32 * 2.0 - 1.0
            })
            .collect()
    }

    #[test]
    fn startup_matches_full_convolution_and_separate_band_buffers() {
        // Group delays shorter than, equal to and longer than a hop.
        for taps in [63, 2047, 2049, 2051, 8193] {
            let bank = FirCrossoverBank::with_taps(&[90., 600., 3000.], 48_000, taps, 100.);
            assert!(bank.finite);
            for phase in [0, 213, BLOCK - 1] {
                let mut state = bank.make_state_at_phase(phase);
                bank.warm_up(&mut state);
                for _ in 0..2 {
                    assert_eq!(state.filled, 0);
                    assert_eq!(state.input.pending_len(), phase);
                    let mut padded = noise((bank.partitions + 2) * BLOCK);
                    padded[..phase].fill(0.0);
                    padded[phase] = -0.0;
                    let mut input = bank.plan.make_input(bank.partitions);
                    let mut scratch = bank.plan.make_scratch();
                    let mut upper = vec![0.0; BLOCK];
                    for (hop, block) in padded.as_chunks::<BLOCK>().0.iter().enumerate() {
                        for &x in block {
                            input.push(x);
                        }
                        bank.plan.analyze(&mut input);
                        for &x in &block[state.input.pending_len()..] {
                            state.input.push(x);
                        }
                        bank.process_pending(&mut state);

                        let mut lower = vec![0.0; BLOCK];
                        for (b, kernel) in bank.lowpasses.iter().enumerate() {
                            bank.plan
                                .synthesize(&input, kernel, &mut scratch, &mut upper);
                            for (i, &sample) in upper.iter().enumerate() {
                                let expected = if b == 0 { sample } else { sample - lower[i] };
                                assert_eq!(state.out[b][i].to_bits(), expected.to_bits());
                            }
                            std::mem::swap(&mut lower, &mut upper);
                        }
                        for (i, &sample) in lower.iter().enumerate() {
                            let delayed = (hop * BLOCK + i)
                                .checked_sub(bank.kernel_delay)
                                .map_or(0.0, |j| padded[j]);
                            assert_eq!(
                                state.out.last().unwrap()[i].to_bits(),
                                (delayed - sample).to_bits()
                            );
                        }
                    }
                    state.reset();
                }
            }
        }
    }

    #[test]
    fn block_runs_match_sample_processing_at_hop_boundaries() {
        let input = noise(12 * BLOCK);
        for cutoffs in [
            &[120.0][..],
            &[80.0, 200.0, 500.0],
            &[50.0, 100.0, 200.0, 400.0, 800.0, 1600.0, 3200.0],
        ] {
            let bank = FirCrossoverBank::with_taps(cutoffs, 48_000, 3073, 90.0);
            let last_phase = (0..BLOCK).find(|&c| hop_phase(c) == BLOCK - 1).unwrap();
            for channel in [0, 1, 7, 31, last_phase] {
                let mut reference = bank.make_state_for_channel(channel);
                let mut batched = bank.make_state_for_channel(channel);
                let mut bands: [Vec<f32>; 8] = std::array::from_fn(|_| Vec::new());
                for _ in 0..2 {
                    let mut offset = 0;
                    for len in [
                        0,
                        1,
                        39,
                        40,
                        BLOCK - 1,
                        BLOCK,
                        BLOCK + 1,
                        3 * BLOCK + 37,
                        1,
                        0,
                        257,
                    ] {
                        let mut calls = 0;
                        bank.process_block(len, &mut batched, &mut bands, |i| {
                            assert_eq!(i, calls);
                            calls += 1;
                            input[offset + i]
                        });
                        assert_eq!(calls, len);
                        for (i, &sample) in input[offset..offset + len].iter().enumerate() {
                            let expected = bank.process_sample(sample, &mut reference);
                            for (b, band) in bands.iter().enumerate().take(bank.num_bands) {
                                assert_eq!(
                                    band[i].to_bits(),
                                    expected.get(b).to_bits(),
                                    "channel {channel}, band {b}, sample {i} of {len}"
                                );
                            }
                        }
                        assert_eq!(batched.read_idx, reference.read_idx);
                        assert_eq!(batched.input.pending_len(), reference.input.pending_len());
                        offset += len;
                    }
                    batched.reset();
                    reference.reset();
                }
            }
        }
    }

    /// The defining property: bands sum to a pure delay of the input, exact
    /// up to f32 rounding, for arbitrary full-band material. This holds by
    /// construction (telescoping) regardless of the window design, so the
    /// tolerance is float error only.
    #[test]
    fn bands_sum_to_pure_delay() {
        let sample_rate = 48000u32;
        let bank = FirCrossoverBank::with_taps(&[120.0, 2000.0], sample_rate, 1023, 90.0);
        assert_eq!(bank.num_bands, 3);
        let mut state = bank.make_state();
        let lat = bank.latency_samples();
        let x = noise(48000);
        let mut max_err = 0.0f32;
        for (i, &s) in x.iter().enumerate() {
            let bands = bank.process_sample(s, &mut state);
            let sum: f32 = (0..bands.len()).map(|b| bands.get(b)).sum();
            let expected = if i >= lat { x[i - lat] } else { 0.0 };
            max_err = max_err.max((sum - expected).abs());
        }
        assert!(
            max_err < 1e-5,
            "band sum must reconstruct the delayed input exactly, max err {max_err}"
        );
    }

    /// A unit impulse must come back (summed) as a unit impulse at exactly
    /// `latency_samples()` — this pins the latency accounting.
    #[test]
    fn impulse_reconstruction_peaks_at_latency() {
        let sample_rate = 48000u32;
        let bank = FirCrossoverBank::with_taps(&[120.0], sample_rate, 1023, 90.0);
        let mut state = bank.make_state();
        let lat = bank.latency_samples();
        let run = lat + 4 * BLOCK;
        let mut peak_idx = 0;
        let mut peak = 0.0f32;
        for i in 0..run {
            let x = if i == 0 { 1.0 } else { 0.0 };
            let bands = bank.process_sample(x, &mut state);
            let sum: f32 = (0..bands.len()).map(|b| bands.get(b)).sum();
            if sum.abs() > peak {
                peak = sum.abs();
                peak_idx = i;
            }
        }
        assert_eq!(
            peak_idx, lat,
            "reconstruction impulse must land at the reported latency"
        );
        assert!(
            (peak - 1.0).abs() < 1e-5,
            "impulse must survive with unit gain, got {peak}"
        );
    }

    /// The latency does not depend on where a channel's hops are cut: at
    /// every phase a unit impulse comes back as a unit impulse at exactly
    /// `latency_samples()`, and nowhere else.
    #[test]
    fn impulse_lands_at_latency_at_every_phase() {
        let bank = FirCrossoverBank::with_taps(&[120.0], 48000, 1023, 90.0);
        let lat = bank.latency_samples();
        let run = lat + BLOCK + 1;
        for phase in 0..BLOCK {
            let mut state = bank.make_state_at_phase(phase);
            assert_eq!(state.input.pending_len(), phase);
            for i in 0..run {
                let x = if i == 0 { 1.0 } else { 0.0 };
                let bands = bank.process_sample(x, &mut state);
                let sum: f32 = (0..bands.len()).map(|b| bands.get(b)).sum();
                let want = if i == lat { 1.0 } else { 0.0 };
                assert!(
                    (sum - want).abs() < 1e-5,
                    "phase {phase}: sample {i} is {sum}, the impulse belongs at {lat}"
                );
            }
        }
    }

    /// A channel's phase moves its hops, not its signal: every band matches
    /// the phase-0 state's sample for sample, up to FFT rounding.
    #[test]
    fn channel_phase_leaves_every_band_unchanged() {
        let bank = FirCrossoverBank::with_taps(&[120.0, 2000.0], 48000, 1023, 90.0);
        let x = noise(6 * BLOCK);
        let split = |mut state: FirCrossoverState| -> Vec<SmallBands> {
            x.iter()
                .map(|&s| bank.process_sample(s, &mut state))
                .collect()
        };
        let reference = split(bank.make_state());
        for channel in [1, 2, 3, 5, 10, 15, 31, 117, BLOCK - 1] {
            let staggered = split(bank.make_state_for_channel(channel));
            for (i, (a, b)) in staggered.iter().zip(&reference).enumerate() {
                for band in 0..bank.num_bands {
                    let err = (a.get(band) - b.get(band)).abs();
                    assert!(
                        err < 1e-5,
                        "channel {channel}, band {band}, sample {i}: off by {err}"
                    );
                }
            }
        }
    }

    /// The spread itself, for any run of consecutive channels (the distance
    /// between two phases depends on the index difference only): up to 24
    /// channels never complete two hops within a 40-sample host block, larger
    /// counts stay within one hop of the best any spread could do, and no two
    /// channels share a phase.
    #[test]
    fn channel_phases_are_distinct_and_well_spread() {
        const HOST_BLOCK: usize = 40;
        // Most hops completing inside any HOST_BLOCK consecutive samples.
        let busiest = |start: usize, count: usize| -> usize {
            let mut phases: Vec<usize> = (start..start + count).map(hop_phase).collect();
            phases.sort_unstable();
            (0..count)
                .map(|i| {
                    (0..count)
                        .take_while(|&k| {
                            let next = phases[(i + k) % count] + BLOCK * ((i + k) / count);
                            next - phases[i] < HOST_BLOCK
                        })
                        .count()
                })
                .max()
                .unwrap()
        };
        for start in [0, 1, 10, 12, 16, 37] {
            for count in 1..=128 {
                // No spread can do better than the pigeonhole bound.
                let floor = (count * HOST_BLOCK).div_ceil(BLOCK);
                let got = busiest(start, count);
                assert!(
                    got <= floor + 1,
                    "{count} channels from {start}: {got} hops in one host block (floor {floor})"
                );
                if count <= 24 || [32, 48, 64, 118].contains(&count) {
                    assert_eq!(got, floor, "{count} channels from {start}");
                }
            }
        }
        let mut all: Vec<usize> = (0..BLOCK).map(hop_phase).collect();
        all.sort_unstable();
        assert!(all.iter().copied().eq(0..BLOCK), "phases must not collide");
        assert_eq!(hop_phase(BLOCK + 5), hop_phase(5), "the spread wraps");
    }

    /// `reset` puts a channel back at its own phase with no memory: what
    /// follows is bit for bit what a fresh state of that channel produces.
    #[test]
    fn reset_restores_the_channel_phase() {
        let bank = FirCrossoverBank::with_taps(&[120.0, 2000.0], 48000, 1023, 90.0);
        let x = noise(4 * BLOCK);
        let split = |state: &mut FirCrossoverState| -> Vec<u32> {
            x.iter()
                .flat_map(|&s| {
                    let bands = bank.process_sample(s, state);
                    (0..bands.len()).map(move |b| bands.get(b).to_bits())
                })
                .collect()
        };
        let channel = 5;
        let mut state = bank.make_state_for_channel(channel);
        assert_eq!(state.input.pending_len(), hop_phase(channel));
        let fresh = split(&mut state);
        // Stop mid-hop, so the reset has pending input and a read position to undo.
        for &s in &x[..BLOCK / 3] {
            bank.process_sample(s, &mut state);
        }
        state.reset();
        assert_eq!(state.input.pending_len(), hop_phase(channel));
        assert_eq!(split(&mut state), fresh);
    }

    /// Steady-state amplitude of one band for a unit sine, RMS·√2 over the
    /// second half of a 2 s run (settle covers latency + kernel length).
    fn band_amplitude(bank: &FirCrossoverBank, band: usize, freq: f32, sample_rate: u32) -> f32 {
        let mut state = bank.make_state();
        let n = 2 * sample_rate as usize;
        let mut acc = 0.0f64;
        for i in 0..n {
            let t = i as f32 / sample_rate as f32;
            let x = (2.0 * std::f32::consts::PI * freq * t).sin();
            let bands = bank.process_sample(x, &mut state);
            if i >= n / 2 {
                let v = bands.get(band) as f64;
                acc += v * v;
            }
        }
        ((acc / (n / 2) as f64).sqrt() * std::f64::consts::SQRT_2) as f32
    }

    /// Lowpass band: flat passband (within the Kaiser ripple), −6 dB at the
    /// cutoff (windowed sinc hits 0.5 at fc, matching the LR4 convention),
    /// and the designed stopband depth past the transition band.
    /// 1023 taps at 48 kHz give a ±134 Hz transition half-width, so a 1 kHz
    /// cutoff keeps 250–500 Hz in the passband and 2 kHz in the stopband.
    #[test]
    fn fir_lowpass_frequency_response() {
        let sample_rate = 48000u32;
        let bank = FirCrossoverBank::with_taps(&[1000.0], sample_rate, 1023, 90.0);
        for freq in [250.0, 500.0] {
            let a = band_amplitude(&bank, 0, freq, sample_rate);
            assert!(
                (0.999..=1.001).contains(&a),
                "LP passband must be flat at {freq} Hz, got {a}"
            );
        }
        let at_fc = band_amplitude(&bank, 0, 1000.0, sample_rate);
        assert!(
            (at_fc - 0.5).abs() < 0.02,
            "LP at fc must sit at −6 dB (0.5), got {at_fc}"
        );
        let stop = band_amplitude(&bank, 0, 2000.0, sample_rate);
        assert!(
            stop < 2e-4,
            "LP one octave up must reach the design stopband (≤ −74 dB), got {stop}"
        );
    }

    /// Complement band: flat passband above the cutoff and stopband rejection
    /// below equal to the lowpass's passband ripple — the property the
    /// subtractive IIR design lacked (only ~6 dB/oct there).
    #[test]
    fn fir_highpass_frequency_response() {
        let sample_rate = 48000u32;
        let bank = FirCrossoverBank::with_taps(&[1000.0], sample_rate, 1023, 90.0);
        for freq in [2000.0, 4000.0, 8000.0] {
            let a = band_amplitude(&bank, 1, freq, sample_rate);
            assert!(
                (0.999..=1.001).contains(&a),
                "HP passband must be flat at {freq} Hz, got {a}"
            );
        }
        let at_fc = band_amplitude(&bank, 1, 1000.0, sample_rate);
        assert!(
            (at_fc - 0.5).abs() < 0.02,
            "HP at fc must sit at −6 dB (0.5), got {at_fc}"
        );
        for freq in [250.0, 500.0] {
            let a = band_amplitude(&bank, 1, freq, sample_rate);
            assert!(
                a < 2e-4,
                "HP stopband at {freq} Hz must reach the design depth, got {a}"
            );
        }
    }

    /// Each band impulse response must be symmetric about the reported
    /// latency — that symmetry IS linear phase / constant group delay.
    #[test]
    fn band_impulse_responses_are_linear_phase() {
        let sample_rate = 48000u32;
        let taps = 1023;
        let bank = FirCrossoverBank::with_taps(&[1000.0], sample_rate, taps, 90.0);
        let lat = bank.latency_samples();
        let mut state = bank.make_state();
        let run = lat + taps + 2 * BLOCK;
        let mut irs: Vec<Vec<f32>> = vec![Vec::with_capacity(run); bank.num_bands];
        for i in 0..run {
            let x = if i == 0 { 1.0 } else { 0.0 };
            let bands = bank.process_sample(x, &mut state);
            for (b, ir) in irs.iter_mut().enumerate() {
                ir.push(bands.get(b));
            }
        }
        let half = (taps - 1) / 2;
        for (b, ir) in irs.iter().enumerate() {
            for k in 1..=half {
                let err = (ir[lat - k] - ir[lat + k]).abs();
                assert!(
                    err < 1e-6,
                    "band {b} impulse response must be symmetric (k={k}, err={err})"
                );
            }
        }
    }

    /// Doubling the transition ratio halves the kernel (and the latency):
    /// the ratio is the live tuning surface, so its scaling must stay
    /// monotonic and roughly inverse.
    #[test]
    fn transition_ratio_scales_the_kernel() {
        let sample_rate = 48000;
        let spec = |ratio: f32| FirCrossoverSpec {
            transition_ratio: ratio,
            ..Default::default()
        };
        let narrow = FirCrossoverBank::with_spec(&[80.0], sample_rate, spec(0.5));
        let wide = FirCrossoverBank::with_spec(&[80.0], sample_rate, spec(1.0));
        assert!(wide.taps() < narrow.taps());
        assert!(wide.latency_samples() < narrow.latency_samples());
        let ratio = narrow.taps() as f64 / wide.taps() as f64;
        assert!(
            (1.8..=2.2).contains(&ratio),
            "taps should scale roughly inversely with the transition ratio, got {ratio}"
        );
    }

    /// The default spec must size the kernel from the lowest cutoff and keep
    /// the latency accounting consistent.
    #[test]
    fn default_spec_sizes_from_lowest_cutoff() {
        let bank = FirCrossoverBank::new(&[80.0, 3000.0], 48000);
        assert_eq!(bank.taps() % 2, 1, "type I FIR needs an odd length");
        assert!(
            (3000..=20000).contains(&bank.taps()),
            "default design for an 80 Hz cutoff should land in the thousands of taps, got {}",
            bank.taps()
        );
        assert_eq!(bank.latency_samples(), (bank.taps() - 1) / 2 + BLOCK - 1);
    }
}
