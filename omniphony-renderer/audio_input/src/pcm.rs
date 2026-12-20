//! The linear PCM format the `own` sink takes (the binary's
//! `sync_host::pcm` turns its chunks into frames).

/// The linear PCM the `own` sink takes beside the IEC 958 formats: the
/// renderer's rate, on the fixed 7.1 input map (L R C LFE Ls Rs Lb Rb).
pub const PCM_RATE_HZ: u32 = 48_000;
pub const PCM_CHANNELS: u32 = 8;
