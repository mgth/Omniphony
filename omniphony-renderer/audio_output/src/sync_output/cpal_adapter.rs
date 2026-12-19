//! cpal adapter for the [`OutputCore`] (ASIO on Windows, CoreAudio on macOS).
//!
//! cpal 0.18 does not hand the callback the driver's sample position (spike
//! S2 §3–4), so this adapter builds the timing from what it can see:
//!
//! - **time**: the reference clock read at callback entry. Its jitter is the
//!   callback's scheduling jitter; the device DLL's 0.01 Hz bandwidth filters
//!   it (S2: the estimate still holds with 1 ms-quantised timestamps).
//! - **position**: the frames handed to the device so far. An xrun the driver
//!   swallows shifts it, which the DLL sees as a phase step and absorbs.
//! - **heard delay**: one buffer, the cycle's frames at the stream's rate,
//!   as cpal 0.15's `playback − callback` was on every host; the device's
//!   real latency is a constant the latency target absorbs. cpal 0.18's
//!   timestamp adds the driver's reported output latency (ASIO), the
//!   stream's padding and latency (WASAPI) or the device's buffer depth,
//!   safety offset and latency (CoreAudio). Feeding
//!   that to the servo moves its floor by the same amount, above the target
//!   on a device that reports a long latency, so it waits for hardware
//!   checks before it is used.
//!
//! cpal 0.18 also reports through the error callback events that do not stop
//! the stream (an xrun, possibly every cycle and from the device thread; a
//! default-device reroute; a refused realtime promotion) and one that asks
//! for the stream to be built again (`StreamInvalidated`: an ASIO reset or
//! resync request, a rate change on the device, a WASAPI default endpoint
//! change). The first are not
//! failures; the second sets [`StreamWatch::invalidated`] for the owner to
//! reopen the output; anything else sets [`StreamWatch::failed`].
//!
//! Forwarding ASIO's `samplePosition`/`systemTime` and CoreAudio's
//! `mSampleTime`/`mHostTime` needs a small cpal patch; it is a
//! Phase 3 follow-up that has to be verified on Windows and macOS hardware.
//!
//! The stream is opened in the device's own sample format; anything but
//! `f32` is converted from a scratch buffer sized once here. The callback
//! never allocates and never logs: a cycle larger than that scratch is played
//! as silence and marks the stream as failed, for its owner to report.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow};
use cpal::traits::{DeviceTrait, StreamTrait};

use super::clock::reference_now_s;
use super::core::{DeviceTiming, OutputCore};

/// Largest device cycle the converting path sizes its scratch for (frames).
pub const MAX_CYCLE_FRAMES: usize = 8192;

/// What a stream's error callback tells its owner.
#[derive(Clone, Default)]
pub struct StreamWatch {
    /// The stream stopped for good: a device that went away, a backend
    /// error, a cycle larger than the converting path takes.
    pub failed: Arc<AtomicBool>,
    /// The stream must be built again on the same device (cpal's
    /// `StreamInvalidated`).
    pub invalidated: Arc<AtomicBool>,
}

/// A running cpal stream. Dropping it stops the stream.
pub struct CpalSyncOutput {
    stream: cpal::Stream,
}

impl CpalSyncOutput {
    /// Open `device` with `config` in `format` and start calling `core`.
    pub fn start(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        format: cpal::SampleFormat,
        core: OutputCore,
    ) -> Result<Self> {
        Self::start_watched(device, config, format, core, StreamWatch::default())
    }

    /// [`start`](Self::start), with `watch` told what the stream's error
    /// callback reports.
    pub fn start_watched(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        format: cpal::SampleFormat,
        core: OutputCore,
        watch: StreamWatch,
    ) -> Result<Self> {
        let channels = config.channels as usize;
        let rate = f64::from(config.sample_rate);
        let stream = match format {
            cpal::SampleFormat::F32 => {
                build::<f32>(device, config, core, channels, rate, watch.clone())?
            }
            cpal::SampleFormat::I32 => {
                build::<i32>(device, config, core, channels, rate, watch.clone())?
            }
            cpal::SampleFormat::I16 => {
                build::<i16>(device, config, core, channels, rate, watch.clone())?
            }
            cpal::SampleFormat::U16 => {
                build::<u16>(device, config, core, channels, rate, watch.clone())?
            }
            cpal::SampleFormat::F64 => {
                build::<f64>(device, config, core, channels, rate, watch.clone())?
            }
            other => return Err(anyhow!("unsupported output sample format {other:?}")),
        };
        stream.play()?;
        Ok(Self { stream })
    }

    /// Pause the device stream (it resumes on [`resume`](Self::resume)).
    pub fn pause(&self) -> Result<()> {
        self.stream.pause().map_err(Into::into)
    }

    pub fn resume(&self) -> Result<()> {
        self.stream.play().map_err(Into::into)
    }
}

/// What the callback keeps between cycles.
struct Callback {
    core: OutputCore,
    channels: usize,
    rate: f64,
    position: u64,
    /// Set when the stream cannot be played (a cycle larger than the
    /// converting path's scratch): the callback says nothing itself.
    failed: Arc<AtomicBool>,
}

impl Callback {
    fn cycle(&mut self, buf: &mut [f32]) {
        let frames = buf.len() / self.channels.max(1);
        let timing = DeviceTiming {
            t_s: reference_now_s(),
            position_frames: self.position as f64,
            // One buffer (see the module doc), not cpal's timestamp.
            heard_delay_s: frames as f64 / self.rate,
        };
        self.core.process(timing, buf, self.channels);
        self.position += frames as u64;
    }

    fn silence_oversize(&mut self, frames: usize) {
        // Not a log line: this is the device's thread. The owner reads the
        // flag as "the output is not playing".
        self.failed.store(true, Ordering::Relaxed);
        self.position += frames as u64;
    }
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    core: OutputCore,
    channels: usize,
    rate: f64,
    watch: StreamWatch,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample + cpal::FromSample<f32> + 'static,
{
    let mut cb = Callback {
        core,
        channels,
        rate,
        position: 0,
        failed: Arc::clone(&watch.failed),
    };
    let err_fn = move |err: cpal::Error| match err.kind() {
        // Reported from the device thread, as often as every cycle, and the
        // stream keeps playing: not a log line, and not a failure (the DLL
        // absorbs the phase step, as it did when cpal 0.15 kept xruns to
        // itself).
        cpal::ErrorKind::Xrun => {}
        // The stream keeps playing.
        cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied => {
            log::warn!("output stream: {err}");
        }
        // The device is still there but the stream no longer matches it: an
        // ASIO reset or resync request, a rate changed under the stream. The
        // owner builds it again.
        cpal::ErrorKind::StreamInvalidated => {
            log::warn!("output stream invalidated: {err}");
            watch.invalidated.store(true, Ordering::Relaxed);
        }
        _ => {
            log::error!("output stream error: {err}");
            watch.failed.store(true, Ordering::Relaxed);
        }
    };
    let stream = if T::FORMAT == cpal::SampleFormat::F32 {
        device.build_output_stream(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| cb.cycle(data),
            err_fn,
            None,
        )?
    } else {
        let mut scratch = vec![0.0f32; MAX_CYCLE_FRAMES * channels.max(1)];
        device.build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                if data.len() > scratch.len() {
                    cb.silence_oversize(data.len() / channels.max(1));
                    data.fill(T::from_sample(0.0f32));
                    return;
                }
                let buf = &mut scratch[..data.len()];
                cb.cycle(buf);
                for (out, &s) in data.iter_mut().zip(buf.iter()) {
                    *out = T::from_sample(s);
                }
            },
            err_fn,
            None,
        )?
    };
    Ok(stream)
}
