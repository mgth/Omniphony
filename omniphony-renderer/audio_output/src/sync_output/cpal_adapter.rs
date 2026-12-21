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
//! The stream is opened in the device's own sample format, any of cpal's PCM
//! formats ([`playable`]); anything but `f32` is converted from a scratch
//! buffer sized once here. The callback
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
        let build = builder(format)
            .ok_or_else(|| anyhow!("unsupported output sample format {format:?}"))?;
        let stream = build(device, config, core, channels, rate, watch)?;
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

/// What the owner is told of an error the stream reports.
#[derive(Debug, PartialEq, Eq)]
enum Reaction {
    /// Nothing: reported from the device thread, as often as every cycle,
    /// and the stream keeps playing (an xrun; the DLL absorbs the phase
    /// step, as it did when cpal 0.15 kept xruns to itself).
    None,
    /// A warning: the stream keeps playing.
    Warn,
    /// The device is still there but the stream no longer matches it (an
    /// ASIO reset or resync request, a rate changed under the stream): the
    /// owner builds it again.
    Invalidated,
    /// The stream stopped for good.
    Failed,
}

/// How cpal's WASAPI host begins the error it reports when its output thread
/// could be raised neither through MMCSS nor to time-critical priority. That error carries the kind of the Windows error, not
/// `RealtimeDenied`, and the stream keeps playing at normal priority.
const PRIORITY_NOT_RAISED: &str = "Failed to promote audio thread to real-time priority";

fn reaction(err: &cpal::Error) -> Reaction {
    match err.kind() {
        cpal::ErrorKind::Xrun => Reaction::None,
        cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied => Reaction::Warn,
        cpal::ErrorKind::StreamInvalidated => Reaction::Invalidated,
        _ if err
            .message()
            .is_some_and(|m| m.starts_with(PRIORITY_NOT_RAISED)) =>
        {
            Reaction::Warn
        }
        _ => Reaction::Failed,
    }
}

/// Builds a stream in one sample format.
type Builder = fn(
    &cpal::Device,
    cpal::StreamConfig,
    OutputCore,
    usize,
    f64,
    StreamWatch,
) -> Result<cpal::Stream>;

/// The stream builder for `format`: every PCM format cpal has (cpal 0.18
/// lists an ASIO driver's packed 24-bit channels as `I24`). DSD is not PCM.
fn builder(format: cpal::SampleFormat) -> Option<Builder> {
    use cpal::SampleFormat as F;
    Some(match format {
        F::F32 => build::<f32>,
        F::F64 => build::<f64>,
        F::I8 => build::<i8>,
        F::I16 => build::<i16>,
        F::I24 => build::<cpal::I24>,
        F::I32 => build::<i32>,
        F::I64 => build::<i64>,
        F::U8 => build::<u8>,
        F::U16 => build::<u16>,
        F::U24 => build::<cpal::U24>,
        F::U32 => build::<u32>,
        F::U64 => build::<u64>,
        _ => return None,
    })
}

/// Whether a stream in `format` can be played: negotiation offers no other.
pub fn playable(format: cpal::SampleFormat) -> bool {
    builder(format).is_some()
}

/// Whether cpal's ASIO host opens a stream in `format`. It lists a driver's
/// Float64 sample types as `F64`, but its stream check takes I16, I24, I32
/// and F32 only, and refuses the rest before building the stream.
pub fn asio_opens(format: cpal::SampleFormat) -> bool {
    use cpal::SampleFormat as F;
    matches!(format, F::I16 | F::I24 | F::I32 | F::F32)
}

/// Whether a stream in `format` can be played on `host`: [`playable`], and
/// one the host opens ([`asio_opens`] on ASIO). Negotiation, the device
/// lists and the default device all go by it, so a device the host cannot
/// open is neither chosen nor listed.
pub fn opens(host: cpal::HostId, format: cpal::SampleFormat) -> bool {
    #[cfg(target_os = "windows")]
    if host == cpal::HostId::Asio && !asio_opens(format) {
        return false;
    }
    #[cfg(not(target_os = "windows"))]
    let _ = host;
    playable(format)
}

/// The largest f32 below 1.0: full scale in every integer format. 1.0 is
/// one step past it, which a 24-bit conversion does not saturate (it wraps
/// to negative full scale).
const BELOW_ONE: f32 = 1.0 - f32::EPSILON / 2.0;

/// The f32 cycle in the device's format; clipped to full scale in an
/// integer one.
fn convert<T: cpal::SizedSample + cpal::FromSample<f32>>(out: &mut [T], cycle: &[f32]) {
    let float = T::FORMAT.is_float();
    for (out, &s) in out.iter_mut().zip(cycle) {
        let s = if float { s } else { s.clamp(-1.0, BELOW_ONE) };
        *out = cpal::FromSample::from_sample_(s);
    }
}

/// Fills `data` with silence in its format: the equilibrium of an unsigned
/// one, all-zero bytes otherwise.
pub fn fill_silence(data: &mut cpal::Data) {
    fn fill<T: cpal::SizedSample>(data: &mut cpal::Data) -> bool {
        data.as_slice_mut::<T>()
            .map(|samples| samples.fill(T::EQUILIBRIUM))
            .is_some()
    }
    let filled = match data.sample_format() {
        cpal::SampleFormat::U8 => fill::<u8>(data),
        cpal::SampleFormat::U16 => fill::<u16>(data),
        cpal::SampleFormat::U24 => fill::<cpal::U24>(data),
        cpal::SampleFormat::U32 => fill::<u32>(data),
        cpal::SampleFormat::U64 => fill::<u64>(data),
        _ => false,
    };
    if !filled {
        data.bytes_mut().fill(0);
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
    let err_fn = move |err: cpal::Error| match reaction(&err) {
        Reaction::None => {}
        Reaction::Warn => log::warn!("output stream: {err}"),
        Reaction::Invalidated => {
            log::warn!("output stream invalidated: {err}");
            watch.invalidated.store(true, Ordering::Relaxed);
        }
        Reaction::Failed => {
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
                convert(data, buf);
            },
            err_fn,
            None,
        )?
    };
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::SampleFormat as F;

    #[test]
    fn every_pcm_format_is_playable_and_dsd_is_not() {
        for format in [
            F::I8,
            F::I16,
            F::I24,
            F::I32,
            F::I64,
            F::U8,
            F::U16,
            F::U24,
            F::U32,
            F::U64,
            F::F32,
            F::F64,
        ] {
            assert!(playable(format), "{format:?}");
        }
        for format in [F::DsdU8, F::DsdU16, F::DsdU32] {
            assert!(!playable(format), "{format:?}");
        }
    }

    /// cpal's ASIO host lists a Float64 driver as `F64` and refuses to open
    /// it: only the formats its stream check takes count there, each of
    /// which the adapter plays.
    #[test]
    fn asio_opens_the_formats_its_stream_check_takes() {
        for format in [F::I16, F::I24, F::I32, F::F32] {
            assert!(asio_opens(format), "{format:?}");
            assert!(playable(format), "{format:?}");
        }
        for format in [
            F::F64,
            F::I8,
            F::I64,
            F::U8,
            F::U16,
            F::U24,
            F::U32,
            F::U64,
            F::DsdU8,
        ] {
            assert!(!asio_opens(format), "{format:?}");
        }
    }

    /// On the ASIO host, a format counts only if cpal's ASIO stream check
    /// takes it.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_asio_host_opens_no_float64() {
        let asio = cpal::HostId::Asio;
        assert!(!opens(asio, F::F64));
        assert!(!opens(asio, F::U16));
        for format in [F::I16, F::I24, F::I32, F::F32] {
            assert!(opens(asio, format), "{format:?}");
        }
    }

    /// Off ASIO, a host opens what the adapter plays.
    #[test]
    fn other_hosts_open_what_the_adapter_plays() {
        let host = cpal::default_host().id();
        for format in [F::F64, F::I16, F::U8, F::DsdU8] {
            assert_eq!(opens(host, format), playable(format), "{format:?}");
        }
    }

    #[test]
    fn errors_that_leave_the_stream_playing_do_not_fail_it() {
        assert_eq!(
            reaction(&cpal::Error::new(cpal::ErrorKind::Xrun)),
            Reaction::None
        );
        for kind in [
            cpal::ErrorKind::DeviceChanged,
            cpal::ErrorKind::RealtimeDenied,
        ] {
            assert_eq!(
                reaction(&cpal::Error::new(kind)),
                Reaction::Warn,
                "{kind:?}"
            );
        }
        // WASAPI's fallback refused too: the Windows error's kind, cpal's text.
        let refused = cpal::Error::with_message(
            cpal::ErrorKind::PermissionDenied,
            format!("{PRIORITY_NOT_RAISED}: Access is denied. (0x80070005)"),
        );
        assert_eq!(reaction(&refused), Reaction::Warn);
        assert_eq!(
            reaction(&cpal::Error::new(cpal::ErrorKind::StreamInvalidated)),
            Reaction::Invalidated
        );
        assert_eq!(
            reaction(&cpal::Error::with_message(
                cpal::ErrorKind::DeviceNotAvailable,
                "gone"
            )),
            Reaction::Failed
        );
    }

    #[test]
    fn packed_24_bit_samples_are_converted() {
        // Full scale and past it clip, never wrap to the other end.
        let cycle = [0.0, 0.5, -0.5, -1.0, 1.0, 1.5, -1.5];
        let top = (1 << 23) - 1;
        let mut signed = [<cpal::I24 as cpal::Sample>::EQUILIBRIUM; 7];
        convert(&mut signed, &cycle);
        let signed: Vec<i32> = signed.iter().map(|s| s.inner()).collect();
        assert_eq!(
            signed,
            [0, 1 << 22, -(1 << 22), -(1 << 23), top, top, -(1 << 23)]
        );
        let mut unsigned = [<cpal::U24 as cpal::Sample>::EQUILIBRIUM; 7];
        convert(&mut unsigned, &cycle);
        let unsigned: Vec<i32> = unsigned.iter().map(|s| s.inner()).collect();
        let top = (1 << 24) - 1;
        assert_eq!(unsigned, [1 << 23, 3 << 22, 1 << 22, 0, top, top, 0]);
        let mut wide = [0i32; 2];
        convert(&mut wide, &[1.5, -1.5]);
        assert_eq!(wide, [i32::MAX - 127, i32::MIN]);
        // A float format is not clipped.
        let mut double = [0.0f64; 1];
        convert(&mut double, &[1.5]);
        assert_eq!(double, [1.5]);
    }

    #[test]
    fn silence_is_the_formats_equilibrium() {
        let mut bytes = [0xAAu8; 8];
        let mut data =
            unsafe { cpal::Data::from_parts(bytes.as_mut_ptr().cast(), 8, cpal::SampleFormat::U8) };
        fill_silence(&mut data);
        assert_eq!(bytes, [128; 8]);
        let mut words = [7u32; 4];
        let mut data = unsafe {
            cpal::Data::from_parts(words.as_mut_ptr().cast(), 4, cpal::SampleFormat::U32)
        };
        fill_silence(&mut data);
        assert_eq!(words, [1 << 31; 4]);
        let mut signed = [7i16; 4];
        let mut data = unsafe {
            cpal::Data::from_parts(signed.as_mut_ptr().cast(), 4, cpal::SampleFormat::I16)
        };
        fill_silence(&mut data);
        assert_eq!(signed, [0; 4]);
    }
}
