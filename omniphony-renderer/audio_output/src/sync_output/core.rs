//! The output callback body, the same for every backend.
//!
//! A backend adapter calls [`OutputCore::process`] once per device cycle with
//! the cycle's timing and the device buffer. The core:
//!
//! 1. asks the [`Servo`] what to do, from the timing, the resampler's exact
//!    position, the ring's fill and the capture side's clock;
//! 2. executes the plan: leading silence, a skip (whose passed-over frames
//!    are discarded from the ring unread), then exactly the planned frames
//!    through the [`DriftResampler`] at the planned ratio;
//! 3. applies the fades the plan asks for and maps the ring's channels onto
//!    the device's;
//! 4. publishes the servo's telemetry.
//!
//! Nothing here allocates, locks or blocks after construction.

use std::sync::Arc;

use audio_rt::{Consumer, Design, DriftResampler};
use audio_sync::{CallbackInput, Servo, ServoConfig};

use super::source_tap::SourceTap;
use super::telemetry::SyncTelemetry;

/// What a backend knows about one device cycle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeviceTiming {
    /// Start of the cycle on the reference clock (s).
    pub t_s: f64,
    /// Device position at `t_s` (output frames, monotonic).
    pub position_frames: f64,
    /// From `t_s` until the first frame produced now is heard (s).
    pub heard_delay_s: f64,
}

/// Construction parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputCoreConfig {
    /// Channels in the ring (the renderer's layout).
    pub channels: usize,
    /// Largest device cycle the backend will ever ask for (frames).
    pub max_frames: usize,
    pub servo: ServoConfig,
    pub design: Design,
}

impl OutputCoreConfig {
    /// Defaults for `channels` at the given nominal rates.
    pub fn new(
        channels: usize,
        source_rate_hz: u32,
        output_rate_hz: u32,
        max_frames: usize,
    ) -> Self {
        let design = Design::for_rates(source_rate_hz, output_rate_hz);
        let mut servo = ServoConfig {
            source_rate_hz: source_rate_hz as f64,
            output_rate_hz: output_rate_hz as f64,
            ..ServoConfig::default()
        };
        servo.resampler_lookahead_frames = (design.taps / 2) as f64;
        Self {
            channels,
            max_frames,
            servo,
            design,
        }
    }
}

/// See the [module docs](self).
pub struct OutputCore {
    servo: Servo,
    resampler: DriftResampler,
    ring: Consumer,
    tap: Arc<SourceTap>,
    telemetry: Arc<SyncTelemetry>,
    channels: usize,
    max_frames: usize,
    /// The ring's rate (Hz): what its frames are counted at.
    source_rate_hz: f64,
    /// Resampler output before channel mapping and fades.
    scratch: Vec<f32>,
    fade_in_done: usize,
    fade_in_total: usize,
}

impl OutputCore {
    pub fn new(
        config: OutputCoreConfig,
        ring: Consumer,
        tap: Arc<SourceTap>,
        telemetry: Arc<SyncTelemetry>,
    ) -> Self {
        let channels = config.channels.max(1);
        let max_frames = config.max_frames.max(1);
        let nominal = config.servo.source_rate_hz / config.servo.output_rate_hz;
        // Room for the largest ratio the servo can ask for.
        let max_step = nominal
            * (1.0 + config.servo.max_feedforward_deviation)
            * (1.0 + config.servo.max_correction)
            * 1.001;
        let mut resampler = DriftResampler::new(channels, &config.design, max_frames, max_step);
        resampler.reset(ring.consumed() as i64);
        resampler.set_ratio(nominal);
        Self {
            source_rate_hz: config.servo.source_rate_hz,
            servo: Servo::new(config.servo),
            resampler,
            ring,
            tap,
            telemetry,
            channels,
            max_frames,
            scratch: vec![0.0; max_frames * channels],
            fade_in_done: 0,
            fade_in_total: 0,
        }
    }

    pub fn servo(&self) -> &Servo {
        &self.servo
    }

    /// Fill `out` (interleaved, `device_channels` wide) for one cycle and
    /// return the frames written. Device channels beyond the ring's are
    /// zeroed; ring channels beyond the device's are dropped. Every sample of
    /// `out` the cycle does not play is zeroed too (a cycle longer than
    /// `max_frames`, a partial frame): a device buffer is never left holding
    /// what was in it before (#886).
    pub fn process(
        &mut self,
        timing: DeviceTiming,
        out: &mut [f32],
        device_channels: usize,
    ) -> usize {
        let dch = device_channels.max(1);
        let frames = (out.len() / dch).min(self.max_frames);
        let (out, rest) = out.split_at_mut(frames * dch);
        rest.fill(0.0);
        let input = CallbackInput {
            t: timing.t_s,
            device_position: timing.position_frames,
            frames,
            heard_delay_s: timing.heard_delay_s,
            play_position: self.resampler.position().as_f64(),
            available: self.ring.written() as f64,
            source: self.tap.latest(),
            source_offset: self.tap.offset(),
            source_breaks: self.tap.breaks(),
        };
        self.telemetry.publish_heard(
            input.t,
            input.play_position,
            input.heard_delay_s,
            self.source_rate_hz,
        );
        let plan = self.servo.plan(&input);
        let silence = plan.silence_frames.min(frames);
        let played = frames - silence;
        out[..silence * dch].fill(0.0);

        if played > 0 && !self.render(plan.skip_source_frames, plan.ratio, played) {
            out.fill(0.0);
        } else if played > 0 {
            if plan.fade_in_frames > 0 {
                self.fade_in_done = 0;
                self.fade_in_total = plan.fade_in_frames;
            }
            self.apply_fades(played, plan.fade_out);
            map_channels(
                &self.scratch[..played * self.channels],
                self.channels,
                &mut out[silence * dch..],
                dch,
            );
        }
        self.telemetry
            .publish(self.servo.phase(), self.servo.telemetry());
        // Even a silent first cycle can raise the producer's target.
        let config = self.servo.config();
        if config.pacing == audio_sync::Pacing::Device {
            self.telemetry
                .publish_next_cycle(input.t + frames as f64 / config.output_rate_hz);
        }
        frames
    }

    /// Skip, read and resample `played` frames into `scratch`. On a short
    /// ring (the servo plans within what is there, so this means the producer
    /// misbehaved) the resampler restarts at the ring's read front, which the
    /// servo then sees as a latency jump and realigns.
    fn render(&mut self, skip: f64, ratio: f64, played: usize) -> bool {
        if skip > 0.0 {
            let discard = self.resampler.skip(skip);
            if self.ring.discard(discard) < discard {
                return self.short_read();
            }
        }
        self.resampler.prepare(played, ratio);
        if !self.ring.read_exact(self.resampler.input_slot()) {
            return self.short_read();
        }
        self.resampler
            .render(&mut self.scratch[..played * self.channels]);
        true
    }

    fn short_read(&mut self) -> bool {
        self.telemetry.note_short_read();
        self.resampler.reset(self.ring.consumed() as i64);
        false
    }

    fn apply_fades(&mut self, played: usize, fade_out: bool) {
        let c = self.channels;
        let scratch = &mut self.scratch[..played * c];
        if self.fade_in_done < self.fade_in_total {
            let total = self.fade_in_total as f32;
            for frame in scratch.chunks_exact_mut(c) {
                if self.fade_in_done >= self.fade_in_total {
                    break;
                }
                let g = self.fade_in_done as f32 / total;
                frame.iter_mut().for_each(|s| *s *= g);
                self.fade_in_done += 1;
            }
        }
        if fade_out {
            let n = played as f32;
            for (i, frame) in scratch.chunks_exact_mut(c).enumerate() {
                let g = 1.0 - (i + 1) as f32 / n;
                frame.iter_mut().for_each(|s| *s *= g);
            }
        }
    }
}

/// Copy whole frames from a `src_ch`-wide buffer to a `dst_ch`-wide one.
fn map_channels(src: &[f32], src_ch: usize, dst: &mut [f32], dst_ch: usize) {
    if src_ch == dst_ch && src.len() == dst.len() {
        dst.copy_from_slice(src);
        return;
    }
    let shared = src_ch.min(dst_ch);
    for (s, d) in src.chunks_exact(src_ch).zip(dst.chunks_exact_mut(dst_ch)) {
        d[..shared].copy_from_slice(&s[..shared]);
        d[shared..].fill(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_paced_cycles_follow_the_current_device_quantum() {
        let (_tx, rx) = audio_rt::frame_ring(2, 4096);
        let telemetry = Arc::new(SyncTelemetry::new());
        let mut config = OutputCoreConfig::new(2, 44_100, 48_000, 512);
        config.servo.pacing = audio_sync::Pacing::Device;
        let mut core = OutputCore::new(config, rx, Arc::new(SourceTap::new()), telemetry.clone());
        assert_eq!(telemetry.next_cycle_s(), 0.0);
        let mut pos = 0;
        for frames in [40, 512, 128] {
            let timing = DeviceTiming {
                t_s: 1.0 + pos as f64 / 48_000.0,
                position_frames: pos as f64,
                heard_delay_s: 0.01,
            };
            let mut out = vec![1.0; frames * 2];
            assert_eq!(core.process(timing, &mut out, 2), frames);
            assert!(out.iter().all(|&s| s == 0.0));
            pos += frames;
            let expected = 1.0 + pos as f64 / 48_000.0;
            assert!((telemetry.next_cycle_s() - expected).abs() < 1e-12);
        }
    }

    #[test]
    fn matching_channels_copy_all_sample_bits() {
        let src = [-0.0f32, 1.0, -0.5, 0.125];
        let mut dst = [0.0; 4];
        map_channels(&src, 2, &mut dst, 2);
        assert_eq!(dst.map(f32::to_bits), src.map(f32::to_bits));
    }

    #[test]
    fn channels_map_onto_wider_and_narrower_devices() {
        let src = [1.0, 2.0, 3.0, 4.0];
        let mut wide = [9.0; 6];
        map_channels(&src, 2, &mut wide, 3);
        assert_eq!(wide, [1.0, 2.0, 0.0, 3.0, 4.0, 0.0]);
        let mut narrow = [9.0; 2];
        map_channels(&src, 2, &mut narrow, 1);
        assert_eq!(narrow, [1.0, 3.0]);
    }

    /// #886: a 12-speaker layout on a 64-channel device. Whatever the
    /// device buffer held before the cycle, every channel past the layout's
    /// is zero after it, in every phase the servo goes through (leading
    /// silence, playing), and so is every sample past the frames a cycle
    /// can play (a cycle longer than `max_frames`, a partial frame).
    #[test]
    fn nothing_past_the_layout_survives_a_cycle() {
        const LAYOUT: usize = 12;
        const DEVICE: usize = 64;
        const MAX: usize = 256;
        const RATE: f64 = 48_000.0;
        let (mut tx, rx) = audio_rt::frame_ring(LAYOUT, 1 << 15);
        let tap = Arc::new(SourceTap::new());
        let telemetry = Arc::new(SyncTelemetry::new());
        let mut config = OutputCoreConfig::new(LAYOUT, 48_000, 48_000, MAX);
        config.servo.target_latency_s = 0.02;
        let mut core = OutputCore::new(config, rx, Arc::clone(&tap), telemetry);

        // A cycle longer than the core plays, plus a partial frame.
        let len = (MAX + 7) * DEVICE + 5;
        let mut out = vec![0.0f32; len];
        let mut pushed = 0u64;
        let mut chunk = Vec::new();
        let mut played_any = false;
        for k in 0..400u64 {
            let t = k as f64 * MAX as f64 / RATE;
            // The source keeps ahead: every layout channel is non-zero.
            let received = ((t * RATE) as u64 / MAX as u64 + 4) * MAX as u64;
            tap.publish(received as f64 / RATE, received);
            if received > pushed {
                chunk.clear();
                for _ in pushed..received {
                    chunk.extend((0..LAYOUT).map(|c| 0.5 + c as f32 * 0.01));
                }
                pushed += tx.push(&chunk) as u64;
            }
            // Garbage left in the device buffer by whatever ran before.
            out.fill(f32::MAX);
            let timing = DeviceTiming {
                t_s: t,
                position_frames: (k * MAX as u64) as f64,
                heard_delay_s: MAX as f64 / RATE,
            };
            let frames = core.process(timing, &mut out, DEVICE);
            assert_eq!(frames, MAX);
            for frame in out[..MAX * DEVICE].as_chunks::<DEVICE>().0 {
                assert!(
                    frame[LAYOUT..].iter().all(|&s| s == 0.0),
                    "cycle {k}: a channel past the layout was left non-zero"
                );
                assert!(frame[..LAYOUT].iter().all(|&s| s != f32::MAX));
                played_any |= frame[0] != 0.0;
            }
            assert!(
                out[MAX * DEVICE..].iter().all(|&s| s == 0.0),
                "cycle {k}: the samples past the played frames were left as they were"
            );
        }
        assert!(played_any, "the source was never played");
    }
}
