//! ABI.md, "End of stream", through the C functions, on a decoder scripted
//! in-process: frames without a sample among the others must not pass for the
//! end.

use super::*;
use abi_stable::prefix_type::PrefixTypeTrait;
use abi_stable::sabi_trait::prelude::TD_Opaque;
use abi_stable::std_types::{ROption, RSlice, RStr, RString, RVec};
use bridge_api::*;
use orender_engine::bridge_loader::{BridgeLibs, LoadedBridge};
use orender_engine::bridge_set::BridgeSet;
use orender_engine::decode_step::LogLevelSync;
use orender_engine::renderer_build::{HostBuildOptions, build_spatial_renderer};
use renderer::live_params::OutputMode;
use renderer::speaker_layout::SpeakerLayout;
use std::collections::VecDeque;

/// Frame lengths, 0 for metadata alone, first, together, between and last.
const LENGTHS: [u8; 9] = [0, 48, 0, 0, 48, 0, 48, 0, 0];

/// A packet is `[length, held]`: a stereo frame of that many samples, given at
/// once or, `held`, by an empty packet once the input ends. `[length, 0, n]`
/// gives `n` of them at once.
#[derive(Default)]
struct Scripted {
    held: VecDeque<u8>,
}

impl FormatBridge for Scripted {
    fn push_packet(&mut self, data: RSlice<'_, u8>, _: RInputTransport, _: u8) -> RPushResult {
        let mut frames = 1;
        let length = match data.as_slice() {
            [] => self.held.pop_front(),
            [length, 0] => Some(*length),
            [length, 0, n] => {
                frames = usize::from(*n);
                Some(*length)
            }
            [length, ..] => {
                self.held.push_back(*length);
                None
            }
        };
        let frame = |length: u8| RDecodedFrame {
            sampling_frequency: 48_000,
            sample_count: length.into(),
            channel_count: 2,
            pcm: RVec::from(vec![1_000_000; 2 * usize::from(length)]),
            channel_labels: RVec::from(vec![RChannelLabel::L, RChannelLabel::R]),
            metadata: RVec::new(),
            drc_gain: 1.0,
            drc_ramp_duration: 0,
            dialogue_level: ROption::RNone,
            is_new_segment: false,
        };
        RPushResult {
            frames: length.into_iter().cycle().take(frames).map(frame).collect(),
            error_message: RString::new(),
            did_reset: false,
        }
    }
    fn reset(&mut self) {}
    fn is_ready(&self) -> bool {
        true
    }
    fn has_objects(&self) -> bool {
        false
    }
    fn configure(&mut self, _: RStr<'_>, _: RStr<'_>) -> bool {
        true
    }
    fn coordinate_format(&self) -> RCoordinateFormat {
        RCoordinateFormat::Cartesian
    }
    fn vbap_cartesian_defaults(&self) -> RVbapCartesianDefaults {
        RVbapCartesianDefaults {
            x_size: 3,
            y_size: 3,
            z_size: 3,
            z_neg_size: 0,
            allow_negative_z: false,
        }
    }
    fn preferred_vbap_table_mode(&self) -> RVbapTableMode {
        RVbapTableMode::Cartesian
    }
    fn supported_drc_modes(&self) -> RVec<RString> {
        RVec::new()
    }
    fn set_drc_mode(&mut self, _: RStr<'_>) -> bool {
        false
    }
    fn fixed_channel_poses(&self) -> RVec<RChannelPose> {
        RVec::new()
    }
    fn source_label(&self) -> RString {
        RString::new()
    }
}

extern "C" fn new_bridge(_: bool) -> FormatBridgeBox {
    FormatBridge_TO::from_value(Scripted::default(), TD_Opaque)
}
extern "C" fn log_sink(_: usize) {}
extern "C" fn source_families() -> RVec<RSourceFamily> {
    RVec::new()
}
extern "C" fn probe(data: RSlice<'_, u8>, _: RInputTransport, _: u8) -> RProbe {
    RProbe::none(data.len() as u32)
}
extern "C" fn input_codecs() -> RVec<RString> {
    RVec::new()
}

/// A handle as `orender_create` gives, on [`Scripted`].
fn session(layout: SpeakerLayout) -> *mut OrenderRenderer {
    let bridge = new_bridge(false);
    let renderer = build_spatial_renderer(
        &HostBuildOptions::default(),
        layout,
        48_000,
        bridge.vbap_cartesian_defaults(),
        bridge.preferred_vbap_table_mode(),
        None,
    )
    .unwrap();
    let lib = BridgeLib {
        new_bridge,
        set_host_log_sink: log_sink,
        source_families,
        probe,
        input_codecs,
    }
    .leak_into_prefix();
    let loaded = LoadedBridge {
        libs: BridgeLibs::single(lib),
        bridge: BridgeSet::single(bridge),
        log_level: LogLevelSync::new(),
    };
    Box::into_raw(Box::new(Engine::new(loaded, renderer, 48_000))) as *mut OrenderRenderer
}

/// Frames that a packet, or a drain for `None`, gives.
fn call(handle: *mut OrenderRenderer, packet: Option<&[u8]>) -> usize {
    let mut out = [0f32; 8192];
    let (mut frames, mut channels, mut pts) = (usize::MAX, 0, 0);
    let (o, room) = (out.as_mut_ptr(), out.len());
    // SAFETY: a live handle, and buffers of the lengths passed.
    let code = unsafe {
        match packet {
            Some(p) => orender_process(
                handle,
                p.as_ptr(),
                p.len(),
                0,
                o,
                room,
                &mut frames,
                &mut channels,
                &mut pts,
            ),
            None => orender_drain(handle, o, room, &mut frames, &mut channels, &mut pts),
        }
    };
    assert_eq!(code, 0);
    assert!(out[..frames * channels as usize].iter().any(|&s| s != 0.0) || frames == 0);
    frames
}

fn drain(handle: *mut OrenderRenderer) -> usize {
    std::iter::from_fn(|| Some(call(handle, None)).filter(|&frames| frames > 0)).sum()
}

#[test]
fn frames_without_samples_are_not_the_end_of_the_stream() {
    let _lock = SESSION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let all: usize = LENGTHS.iter().map(|&length| usize::from(length)).sum();
    for threaded in [c"off", c"on"] {
        for ahead in [c"off", c"live"] {
            for held in [0, 1] {
                let handle = session(SpeakerLayout::preset_stereo().unwrap());
                orender_engine::overlay::session_started();
                // SAFETY: a live handle and nul-terminated strings.
                unsafe {
                    let set = |key: &CStr, value: &CStr| {
                        assert_eq!(orender_set_option(handle, key.as_ptr(), value.as_ptr()), 0);
                    };
                    set(c"decode_thread", threaded);
                    set(c"look_ahead", ahead);
                    let engine = &*(handle as *const Engine);
                    engine.renderer_control().live.write().options.object_curves = true;
                }
                let mut played: usize = LENGTHS
                    .iter()
                    .map(|&length| call(handle, Some(&[length, held])))
                    .sum();
                played += drain(handle);
                assert_eq!(played, if held == 0 { all } else { 0 });
                loop {
                    let more = call(handle, Some(&[])) + drain(handle);
                    if more == 0 {
                        break;
                    }
                    played += more;
                }
                assert_eq!(played, all, "{threaded:?}, {ahead:?}, held {held}");
                // SAFETY: made by `session`, freed once.
                unsafe { orender_destroy(handle) };
            }
        }
    }
}

/// Two packets are given back in one call while the look-ahead shrinks: not
/// when the output changes width, a call having one. What follows the change in
/// its own packet is lost with the look-ahead or not.
#[test]
fn no_packet_is_lost_when_the_output_changes_width_as_the_look_ahead_ends() {
    let _lock = SESSION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // In all, more than what the look-ahead holds.
    const PACKETS: usize = 150;
    let lost = |ahead: &CStr, threaded: &CStr, to_headphones: bool, packet: [u8; 3]| {
        let handle = session(SpeakerLayout::preset("5.1").unwrap());
        orender_engine::overlay::session_started();
        // SAFETY: a live handle and nul-terminated strings.
        unsafe {
            let set = |key: &CStr, value: &CStr| {
                assert_eq!(orender_set_option(handle, key.as_ptr(), value.as_ptr()), 0);
            };
            set(c"decode_thread", threaded);
            set(c"look_ahead", ahead);
        }
        let output = |headphones: bool, curves: bool| {
            // SAFETY: a live handle.
            let engine = unsafe { &*(handle as *const Engine) };
            let control = engine.renderer_control();
            let mut live = control.live.write();
            live.options.object_curves = curves;
            live.binaural.output_mode = if headphones {
                OutputMode::Binaural
            } else {
                OutputMode::SpeakerArray
            };
        };
        // SAFETY: a live handle.
        let width = || unsafe { &*(handle as *const Engine) }.channel_count();
        let give = || -> usize { (0..PACKETS).map(|_| call(handle, Some(&packet))).sum() };
        let all = PACKETS * usize::from(packet[0]) * usize::from(packet[2]);
        output(!to_headphones, true);
        let before = give();
        let first = width();
        assert!(before > 0 && (ahead == c"off" || before < all - 20_000));
        output(to_headphones, false);
        let played = before + give() + drain(handle);
        assert_ne!(width(), first);
        // SAFETY: made by `session`, freed once.
        unsafe { orender_destroy(handle) };
        2 * all - played
    };
    for threaded in [c"off", c"on"] {
        for to_headphones in [true, false] {
            // The fade between the outputs lasts 240 samples: over in one
            // frame, and in the sixth of twelve.
            for (packet, own) in [([255, 0, 1], 0), ([40, 0, 12], 240)] {
                for ahead in [c"off", c"live"] {
                    let lost = lost(ahead, threaded, to_headphones, packet);
                    assert_eq!(lost, own, "{ahead:?}, {threaded:?}, {to_headphones}");
                }
            }
        }
    }
}
