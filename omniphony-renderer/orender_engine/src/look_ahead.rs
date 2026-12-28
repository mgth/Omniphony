//! Decoded packets held back before they are rendered, so that the render of
//! one can take into account what the stream does shortly after it.
//!
//! A queue between the decode and the render, whether the decode runs inline
//! or on its own thread. It differs from the decode thread's queue in what it
//! guarantees: that one hands a packet over as soon as it is decoded and only
//! bounds how far the decode may run ahead, this one hands a packet over only
//! once [`LOOK_AHEAD_NS`] of audio is waiting behind it, or the host drains.
//! One with no audio of its own waits only for those before it.
//!
//! It delays when a packet's audio comes out of the engine, never what comes
//! out nor its place in the stream, so it is no latency of the rendered audio
//! and is not part of `Engine::output_latency_samples`.

use crate::decode_step::DecodedPacket;
use std::collections::VecDeque;

/// Audio waiting behind a packet when it is rendered.
const LOOK_AHEAD_NS: u64 = 500_000_000;

/// Packets held at most, whatever they last: frames that state no length would
/// otherwise pile up. The shortest access units are 600 to the half second.
const MAX_PACKETS: usize = 1024;

/// Samples held at most, whatever rate they are said to be at: half a second
/// at 384 kHz.
const MAX_SAMPLES: u64 = 192_000;

/// One packet waiting to be rendered.
pub(crate) struct HeldPacket {
    pub packet: DecodedPacket,
    /// The host's timestamp for it.
    pub pts: Option<i64>,
    /// Its audio, in nanoseconds: whole ones, rounded up, so the sum held is
    /// exact however long the stream and 600 packets of a 1200th of a second
    /// make the half second.
    ns: u64,
    /// The same in samples.
    samples: u64,
}

impl HeldPacket {
    /// The bridge reported an error for it: rendering it gives the error.
    pub fn failed(&self) -> bool {
        !self.packet.result.error_message.is_empty()
    }

    /// Rendering it gives audio. One that failed, or that only carries a
    /// declaration or metadata, has none to look ahead for.
    fn plays(&self) -> bool {
        !self.failed() && self.packet.has_samples()
    }
}

#[derive(Default)]
pub(crate) struct LookAhead {
    on: bool,
    packets: VecDeque<HeldPacket>,
    held_ns: u64,
    held_samples: u64,
}

impl LookAhead {
    /// Hold packets back from the next one on, or stop doing so: what is held
    /// then becomes due at once, and the caller takes it a few packets per
    /// call.
    pub fn set(&mut self, on: bool) {
        self.on = on;
        self.release_memory();
    }

    pub fn is_on(&self) -> bool {
        self.on
    }

    /// Whether packets go straight from the decode to the render: off, and
    /// nothing left from when it was on.
    pub fn is_idle(&self) -> bool {
        !self.on && self.packets.is_empty()
    }

    /// Take a decoded packet in. One with nothing to render or to report is
    /// dropped here.
    pub fn push(&mut self, packet: DecodedPacket, pts: Option<i64>) {
        let result = &packet.result;
        if result.frames.is_empty()
            && result.error_message.is_empty()
            && !result.did_reset
            && packet.declaration.is_none()
        {
            return;
        }
        // The frames of one that failed are not rendered.
        let (ns, samples) = if result.error_message.is_empty() {
            let frames = result.frames.iter();
            (
                (packet.duration_secs() * 1e9).ceil() as u64,
                frames.map(|frame| u64::from(frame.sample_count)).sum(),
            )
        } else {
            (0, 0)
        };
        self.held_ns = self.held_ns.saturating_add(ns);
        self.held_samples = self.held_samples.saturating_add(samples);
        self.packets.push_back(HeldPacket {
            packet,
            pts,
            ns,
            samples,
        });
    }

    /// The oldest packet, once enough audio waits behind it; at once if it has
    /// none itself, so that a stream whose every packet fails says so from the
    /// first one, as without the look-ahead.
    pub fn pop_due(&mut self) -> Option<HeldPacket> {
        let front = self.packets.front()?;
        let behind = self.held_ns.saturating_sub(front.ns);
        let wanted = if self.on && front.plays() {
            LOOK_AHEAD_NS
        } else {
            0
        };
        let samples_behind = self.held_samples.saturating_sub(front.samples);
        if behind < wanted && self.packets.len() <= MAX_PACKETS && samples_behind < MAX_SAMPLES {
            return None;
        }
        self.pop()
    }

    /// The oldest packet, whatever waits behind it.
    pub fn pop(&mut self) -> Option<HeldPacket> {
        let held = self.packets.pop_front()?;
        self.held_ns = self.held_ns.saturating_sub(held.ns);
        self.held_samples = self.held_samples.saturating_sub(held.samples);
        self.release_memory();
        Some(held)
    }

    /// What is held, oldest first.
    pub fn held(&self) -> impl Iterator<Item = &DecodedPacket> {
        self.packets.iter().map(|held| &held.packet)
    }

    /// Whether the oldest packet is one the bridge failed on.
    pub fn next_failed(&self) -> bool {
        self.packets.front().is_some_and(HeldPacket::failed)
    }

    /// Throw away what is held.
    pub fn clear(&mut self) {
        self.packets.clear();
        self.held_ns = 0;
        self.held_samples = 0;
        self.release_memory();
    }

    /// Off and empty, it keeps no memory.
    fn release_memory(&mut self) {
        if self.is_idle() && self.packets.capacity() > 0 {
            self.packets = VecDeque::new();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use abi_stable::std_types::{ROption, RString, RVec};
    use bridge_api::{RDecodedFrame, RPushResult};

    fn packet(sample_count: u32, rate: u32) -> DecodedPacket {
        let frame = RDecodedFrame {
            sampling_frequency: rate,
            sample_count,
            channel_count: 0,
            pcm: RVec::new(),
            channel_labels: RVec::new(),
            metadata: RVec::new(),
            drc_gain: 1.0,
            drc_ramp_duration: 0,
            dialogue_level: ROption::RNone,
            is_new_segment: false,
        };
        DecodedPacket {
            result: RPushResult {
                frames: RVec::from(vec![frame]),
                error_message: RString::new(),
                did_reset: false,
            },
            decode_ms: 0.0,
            declaration: None,
            declaration_frame: 0,
        }
    }

    fn silent_packet() -> DecodedPacket {
        let mut packet = packet(0, 48_000);
        packet.result.frames.clear();
        packet
    }

    /// Off, it holds no memory, before it was ever on and after.
    #[test]
    fn off_and_empty_it_keeps_no_memory() {
        let mut held = LookAhead::default();
        assert!(held.is_idle());
        held.set(true);
        assert!(!held.is_idle());
        held.push(packet(40, 48_000), None);
        held.set(false);
        assert!(!held.is_idle(), "what it held still has to come out");
        assert!(held.pop_due().is_some());
        assert!(held.is_idle());
        assert_eq!(held.packets.capacity(), 0);
    }

    /// Every packet comes out in order with at least the look-ahead behind it,
    /// whatever the packets' lengths and rates.
    #[test]
    fn a_packet_waits_for_the_look_ahead_behind_it() {
        for (samples, rate) in [(40, 48_000), (40, 44_100), (1536, 48_000), (160, 192_000)] {
            let mut held = LookAhead::default();
            held.set(true);
            let packet_ns = (f64::from(samples) / f64::from(rate) * 1e9).ceil() as u64;
            let mut out = 0;
            for i in 0..5000i64 {
                held.push(packet(samples, rate), Some(i));
                if let Some(due) = held.pop_due() {
                    assert_eq!(due.pts, Some(out));
                    assert!(held.held_ns >= LOOK_AHEAD_NS);
                    assert!(held.held_ns < LOOK_AHEAD_NS + packet_ns);
                    out += 1;
                }
                assert!(held.pop_due().is_none(), "one out for one in");
            }
            while held.pop().is_some() {
                out += 1;
            }
            assert_eq!(out, 5000);
            assert_eq!(held.held_ns, 0);
        }
    }

    /// Frames that state no length cannot pile up without bound, and packets
    /// with nothing in them are not held at all.
    #[test]
    fn packets_of_no_length_are_bounded() {
        let mut held = LookAhead::default();
        held.set(true);
        for _ in 0..3 * MAX_PACKETS {
            held.push(packet(40, 0), None);
            held.pop_due();
            held.push(silent_packet(), None);
        }
        assert_eq!(held.packets.len(), MAX_PACKETS);
    }

    /// Nor can samples said to take no time, or next to none.
    #[test]
    fn samples_at_any_rate_are_bounded() {
        for rate in [0, u32::MAX] {
            let mut held = LookAhead::default();
            held.set(true);
            for _ in 0..500 {
                held.push(packet(1536, rate), None);
                held.pop_due();
                assert!(held.held_samples <= MAX_SAMPLES + 1536);
            }
            assert_eq!(held.packets.len() as u64, MAX_SAMPLES / 1536);
            while held.pop().is_some() {}
            assert_eq!(held.held_samples, 0);
        }
    }
}
