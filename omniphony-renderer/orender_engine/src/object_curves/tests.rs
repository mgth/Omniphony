//! Drawn scenes, played through the curves as the engine plays them, half a
//! second behind the decode, and heard as the renderer moves an object.

use super::*;
use abi_stable::std_types::ROption;
use bridge_api::{RChannelGain, RPushResult};

const RATE: u32 = 48_000;
/// What a delivery stream's ramps are, and its frames here.
const BLOCK: u64 = 1536;
const AHEAD: u64 = 24_000;
/// The objects declared, unless a test says otherwise: all there can be, after
/// two fixed channels.
const DECLARED: [(u32, usize); MAX_OBJECTS] = {
    let mut declared = [(0, 0); MAX_OBJECTS];
    let mut id = 0;
    while id < MAX_OBJECTS {
        declared[id] = (id as u32, id + 2);
        id += 1;
    }
    declared
};

#[derive(Clone, Debug)]
struct Payload {
    at: u64,
    ramp: u32,
    events: Vec<REvent>,
}

fn event(id: u32, pos: [f64; 3]) -> REvent {
    REvent {
        id,
        sample_pos: 0,
        has_pos: true,
        pos,
        gain_db: 0,
        size: [0.0; 3],
        ramp_duration: 0,
    }
}

/// `pos` as a payload states it.
fn rounded(pos: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| (pos[i] / GRID[i]).round() * GRID[i])
}

/// The payloads of objects whose movements are `paths`: every block, all of
/// them, when the code of one has changed, as an encoder sends them.
fn encoded(blocks: u64, paths: &[&dyn Fn(f64) -> [f64; 3]]) -> Vec<Payload> {
    let mut payloads: Vec<Payload> = Vec::new();
    for block in 0..blocks {
        let at = block * BLOCK;
        let seconds = (at + BLOCK) as f64 / f64::from(RATE);
        let events: Vec<REvent> = paths
            .iter()
            .enumerate()
            .map(|(id, path)| event(id as u32, rounded(path(seconds))))
            .collect();
        let same = payloads
            .last()
            .is_some_and(|last| last.events.iter().zip(&events).all(|(a, b)| a.pos == b.pos));
        if !same {
            payloads.push(Payload {
                at,
                ramp: BLOCK as u32,
                events,
            });
        }
    }
    payloads
}

/// A stream of `length` samples in frames of `frame`, one a packet.
fn packets(payloads: &[Payload], length: u64, frame: u64) -> Vec<DecodedPacket> {
    // The bridge's clock does not start with the stream's.
    const CLOCK: u64 = 5_000;
    (0..length / frame)
        .map(|index| {
            let start = index * frame;
            let metadata: Vec<RMetadataFrame> = payloads
                .iter()
                .filter(|p| (start..start + frame).contains(&p.at))
                .map(|p| RMetadataFrame {
                    events: p
                        .events
                        .iter()
                        .map(|e| REvent {
                            sample_pos: p.at + e.sample_pos + CLOCK,
                            ramp_duration: if e.ramp_duration > 0 {
                                e.ramp_duration
                            } else {
                                p.ramp
                            },
                            ..e.clone()
                        })
                        .collect(),
                    object_channels: RVec::new(),
                    channel_gains: vec![RChannelGain {
                        channel: 0,
                        gain_db: -3,
                    }]
                    .into(),
                    name_updates: RVec::new(),
                    sample_pos: start + CLOCK,
                    ramp_duration: p.ramp,
                })
                .collect();
            packet(metadata, frame as u32)
        })
        .collect()
}

fn packet(metadata: Vec<RMetadataFrame>, sample_count: u32) -> DecodedPacket {
    DecodedPacket {
        result: RPushResult {
            frames: vec![RDecodedFrame {
                sampling_frequency: RATE,
                sample_count,
                channel_count: 1,
                pcm: RVec::new(),
                channel_labels: vec![RChannelLabel::Object].into(),
                metadata: metadata.into(),
                drc_gain: 1.0,
                drc_ramp_duration: 0,
                dialogue_level: ROption::RNone,
                is_new_segment: false,
            }]
            .into(),
            error_message: Default::default(),
            did_reset: false,
        },
        decode_ms: 0.0,
        declaration: None,
        declaration_frame: 0,
    }
}

fn length(packet: &DecodedPacket) -> u64 {
    let frames = packet.result.frames.iter();
    frames.map(|f| u64::from(f.sample_count)).sum()
}

/// Release a packet as the engine does, frame by frame.
fn release(curves: &mut ObjectCurves, packet: &mut DecodedPacket) {
    if packet.result.error_message.is_empty() {
        for frame in packet.result.frames.iter_mut() {
            curves.release(frame, &DECLARED);
        }
    }
}

/// Play `stream` through the curves, half a second behind.
fn curved(stream: Vec<DecodedPacket>) -> Vec<DecodedPacket> {
    curved_by(&mut ObjectCurves::default(), stream)
}

fn curved_by(curves: &mut ObjectCurves, stream: Vec<DecodedPacket>) -> Vec<DecodedPacket> {
    let mut held = VecDeque::new();
    let mut ahead = 0;
    let mut out = Vec::new();
    for packet in stream {
        curves.note(&packet);
        ahead += length(&packet);
        held.push_back(packet);
        while let Some(length) = held.front().map(length)
            && ahead - length >= AHEAD
        {
            ahead -= length;
            let mut packet = held.pop_front().unwrap();
            release(curves, &mut packet);
            out.push(packet);
        }
    }
    for mut packet in held {
        release(curves, &mut packet);
        out.push(packet);
    }
    out
}

/// An object as the renderer moves it (`schedule::apply_move`).
#[derive(Clone, Debug)]
struct Heard {
    from: Place,
    to: Place,
    start: u64,
    ramp: u64,
    gain: i8,
}

impl Heard {
    fn at(&self, t: u64) -> Place {
        if t >= self.start + self.ramp {
            return self.to;
        }
        let part = (t - self.start) as f64 / self.ramp as f64;
        std::array::from_fn(|i| self.from[i] + (self.to[i] - self.from[i]) * part)
    }
}

/// How often what is heard is looked at.
const LOOK: u64 = 32;

/// Where object `id` is, every [`LOOK`] samples, and its gain.
fn heard(stream: &[DecodedPacket], id: u32) -> Vec<(Place, i8)> {
    heard_every(LOOK, stream, id)
}

/// The same, every `look` samples.
fn heard_every(look: u64, stream: &[DecodedPacket], id: u32) -> Vec<(Place, i8)> {
    let mut start = 0;
    let mut state: Option<Heard> = None;
    let mut out = Vec::new();
    for packet in stream {
        for frame in packet.result.frames.iter() {
            let end = start + u64::from(frame.sample_count);
            let mut due: Vec<(u64, &REvent)> = Vec::new();
            for meta in frame.metadata.iter() {
                for event in meta.events.iter().filter(|e| e.id == id) {
                    let at = start + (event.sample_pos - meta.sample_pos);
                    assert!(due.last().is_none_or(|last| last.0 <= at), "out of order");
                    assert!(at < end || frame.sample_count == 40, "dated past its frame");
                    due.push((at, event));
                }
            }
            for t in start..end {
                for (_, event) in due.iter().filter(|d| d.0 == t) {
                    let [x, y, z] = event.pos;
                    let [w, d, h] = event.size;
                    let to = [x, y, z, w, d, h];
                    match &mut state {
                        Some(state) => {
                            if state.to != to {
                                state.from = state.at(t);
                                state.to = to;
                                state.start = t;
                                state.ramp = u64::from(event.ramp_duration);
                            }
                            state.gain = event.gain_db;
                        }
                        None => {
                            state = Some(Heard {
                                from: to,
                                to,
                                start: t,
                                ramp: 0,
                                gain: event.gain_db,
                            });
                        }
                    }
                }
                if t % look == 0
                    && let Some(state) = &state
                {
                    out.push((state.at(t), state.gain));
                }
            }
            start = end;
        }
    }
    out
}

/// The most object `id` is off its path stated, in steps; its gains are the
/// stream's all along, and so are its sizes but where it goes back to its path:
/// one that is changing then takes as long.
fn furthest(stated: &[DecodedPacket], drawn: &[DecodedPacket], id: u32) -> f64 {
    let (stated, drawn) = (heard(stated, id), heard(drawn, id));
    assert_eq!(stated.len(), drawn.len());
    let mut most = 0.0f64;
    let mut late = 0;
    for (index, (a, b)) in stated.iter().zip(&drawn).enumerate() {
        assert_eq!(a.1, b.1, "gain at {index}");
        // But for what a place or a size changes by in the millisecond a
        // corner may be passed over by, in the ramps since the last knot but
        // one.
        let since = &stated[index.saturating_sub(100)..(index + 3).min(stated.len())];
        let slack = |i: usize| {
            let changes = since.windows(2).map(|w| (w[1].0[i] - w[0].0[i]).abs());
            1.5 * changes.fold(0.0, f64::max) + 1e-9
        };
        for (i, step) in GRID.iter().enumerate() {
            most = most.max(((a.0[i] - b.0[i]).abs() - slack(i)) / step);
            let (off, size) = (slack(i + 3), b.0[i + 3]);
            if (size - a.0[i + 3]).abs() <= off {
                continue;
            }
            // Behind the stream's, by a quarter of a second at most.
            late += 1;
            let before = &stated[index.saturating_sub(12_000 / LOOK as usize)..=index];
            let sizes = before.iter().map(|place| place.0[i + 3]);
            let (low, high) = sizes.fold((1.0f64, 0.0f64), |(l, h), s| (l.min(s), h.max(s)));
            assert!(
                (low - off..=high + off).contains(&size),
                "size at {index}: {:?} for {:?}",
                b.0,
                a.0
            );
        }
        assert!(
            b.0[0].abs() <= 1.0 && b.0[1].abs() <= 1.0 && (0.0..=1.0).contains(&b.0[2]),
            "out of the room at {index}: {:?}",
            b.0
        );
    }
    assert!(
        late * 100 <= drawn.len(),
        "late {late} times of {}",
        drawn.len()
    );
    most
}

/// The share of the time from `from` to `to`, in seconds, that object `id`
/// stands still on `axis`, and how uneven its speed is there: its standard
/// deviation over its mean.
fn gait(stream: &[DecodedPacket], id: u32, axis: usize, from: f64, to: f64) -> (f64, f64) {
    let heard = heard(stream, id);
    let index = |s: f64| (s * f64::from(RATE)) as usize / LOOK as usize;
    let speeds: Vec<f64> = heard[index(from)..index(to)]
        .windows(2)
        .map(|w| ((w[1].0[axis] - w[0].0[axis]) / GRID[axis]).abs())
        .collect();
    let n = speeds.len() as f64;
    let mean = speeds.iter().sum::<f64>() / n;
    let still = speeds.iter().filter(|&&s| s < 0.1 * mean).count() as f64 / n;
    let spread = (speeds.iter().map(|s| (s - mean).powi(2)).sum::<f64>() / n).sqrt();
    (still, spread / mean)
}

fn events(stream: &[DecodedPacket]) -> Vec<String> {
    let mut start = 0;
    let mut out = Vec::new();
    for frame in stream.iter().flat_map(|p| p.result.frames.iter()) {
        for meta in frame.metadata.iter() {
            for event in meta.events.iter() {
                out.push(format!("{start} {} {event:?}", meta.sample_pos));
            }
        }
        start += u64::from(frame.sample_count);
    }
    out
}

/// Everything about `payloads` comes out as it went in.
fn untouched(payloads: &[Payload], blocks: u64) {
    let length = blocks * BLOCK;
    let stated = events(&packets(payloads, length, BLOCK));
    let drawn = events(&curved(packets(payloads, length, BLOCK)));
    assert!(!stated.is_empty());
    assert_eq!(stated, drawn);
}

/// From left to right in about twelve seconds.
fn walk(t: f64) -> [f64; 3] {
    [-0.8 + t * 0.13, 0.0, 0.0]
}

#[test]
fn a_slow_walk_loses_its_steps() {
    for frame in [BLOCK, 40] {
        let length = 375 * BLOCK;
        let payloads = encoded(375, &[&walk]);
        let stated = packets(&payloads, length, frame);
        let drawn = curved(packets(&payloads, length, frame));
        let (still, uneven) = gait(&stated, 0, 0, 2.0, 11.0);
        assert!(still > 0.5 && uneven > 1.0, "{still} {uneven}");
        let (still, uneven) = gait(&drawn, 0, 0, 2.0, 11.0);
        assert!(still < 0.02 && uneven < 0.25, "{still} {uneven}");
        assert!(furthest(&stated, &drawn, 0) <= REACH);
    }
}

#[test]
fn a_curved_movement_stays_within_reach() {
    let turn = |t: f64| {
        [
            0.7 * (t * 0.4).sin(),
            0.7 * (t * 0.4).cos(),
            0.4 + 0.3 * (t * 0.5).sin(),
        ]
    };
    let payloads = encoded(600, &[&turn]);
    let stated = packets(&payloads, 600 * BLOCK, BLOCK);
    let drawn = curved(packets(&payloads, 600 * BLOCK, BLOCK));
    assert!(furthest(&stated, &drawn, 0) <= REACH);
    let before = gait(&stated, 0, 0, 2.0, 17.0);
    let after = gait(&drawn, 0, 0, 2.0, 17.0);
    assert!(
        after.0 < before.0 / 2.0 && after.1 < before.1 * 0.75,
        "{before:?} {after:?}"
    );
}

#[test]
fn an_object_that_does_not_move_is_left_alone() {
    let still = |_: f64| [0.5, 0.5, 0.0];
    // Restated all the time, as when its gain changes.
    let mut payloads = encoded(1, &[&still]);
    for block in 1..200 {
        let mut next = payloads[0].clone();
        next.at = block * BLOCK;
        next.events[0].gain_db = -((block % 7) as i8);
        payloads.push(next);
    }
    untouched(&payloads, 200);
}

#[test]
fn a_tremble_between_two_codes_is_left_alone() {
    let tremble = |t: f64| [0.5 * GRID[0] + 0.02 * (t * 9.0).sin(), 0.0, 0.0];
    let payloads = encoded(300, &[&tremble]);
    assert!(payloads.len() > 10);
    untouched(&payloads, 300);
}

#[test]
fn jumps_are_left_alone() {
    let jump = |t: f64| {
        let corner = (t / 0.7) as u32 % 4;
        [
            if corner < 2 { -0.6 } else { 0.6 },
            if corner.is_multiple_of(2) { -0.6 } else { 0.6 },
            0.0,
        ]
    };
    untouched(&encoded(400, &[&jump]), 400);
}

/// The one defect the bench found: moves of a few steps with holds between
/// them, which is how such an object moves and not what the grid made of it.
#[test]
fn an_object_that_goes_from_stop_to_stop_is_left_alone() {
    for (steps, every) in [(2.0, 0.4), (3.0, 0.5), (4.0, 0.7), (3.0, 1.0)] {
        let stairs = |t: f64| [-0.9 + (t / every).floor() * steps * GRID[0], 0.0, 0.0];
        let blocks = (every * 14.0 / steps * 2.0 * f64::from(RATE)) as u64 / BLOCK;
        untouched(&encoded(blocks, &[&stairs]), blocks);
    }
}

#[test]
fn positions_nobody_rounded_are_left_alone() {
    let mut payloads = encoded(300, &[&walk]);
    for payload in &mut payloads {
        payload.events[0].pos[0] += 0.4 * GRID[0];
    }
    untouched(&payloads, 300);
}

#[test]
fn moves_at_once_are_left_alone() {
    let mut payloads = encoded(300, &[&walk]);
    for payload in &mut payloads {
        payload.ramp = 0;
    }
    untouched(&payloads, 300);
}

#[test]
fn an_object_beside_a_moving_one_is_heard_as_stated() {
    let still = |_: f64| [0.5, 0.5, 0.0];
    let jump = |t: f64| {
        [
            if ((t / 0.9) as u32).is_multiple_of(2) {
                -0.6
            } else {
                0.6
            },
            0.0,
            0.0,
        ]
    };
    let payloads = encoded(375, &[&still, &walk, &jump]);
    let stated = packets(&payloads, 375 * BLOCK, BLOCK);
    let drawn = curved(packets(&payloads, 375 * BLOCK, BLOCK));
    assert_eq!(heard(&stated, 0), heard(&drawn, 0));
    assert_eq!(heard(&stated, 2), heard(&drawn, 2));
    assert!(gait(&drawn, 1, 0, 2.0, 11.0).0 < 0.05);
}

#[test]
fn sizes_and_gains_are_the_streams_own() {
    let mut payloads = encoded(375, &[&walk]);
    for (index, payload) in payloads.iter_mut().enumerate() {
        let event = &mut payload.events[0];
        event.size = [(index % 5) as f64 / 10.0, (index % 3) as f64 / 7.0, 0.0];
        event.gain_db = -((index % 4) as i8);
    }
    let stated = packets(&payloads, 375 * BLOCK, BLOCK);
    let drawn = curved(packets(&payloads, 375 * BLOCK, BLOCK));
    // Which it checks.
    assert!(furthest(&stated, &drawn, 0) > 0.1);
}

/// What nothing is drawn of has nothing said of it: whatever the renderer has
/// it as, an update added leaves it so.
#[test]
fn an_update_added_is_for_what_is_drawn_alone() {
    let still = |_: f64| [0.5, 0.5, 0.0];
    let stream = || packets(&encoded(300, &[&still, &walk]), 300 * BLOCK, BLOCK);
    let payloads = |stream: &[DecodedPacket]| -> Vec<(usize, Vec<u32>)> {
        let frames = stream.iter().flat_map(|p| p.result.frames.iter());
        let payloads = frames.flat_map(|frame| frame.metadata.iter());
        payloads
            .map(|meta| {
                let ids = meta.events.iter().map(|event| event.id);
                (meta.channel_gains.len(), ids.collect())
            })
            .collect()
    };
    let (stated, drawn) = (payloads(&stream()), payloads(&curved(stream())));
    let added = drawn.iter().filter(|what| **what == (0, vec![1])).count();
    assert!(added > 100, "{added}");
    assert_eq!(drawn.len(), stated.len() + added);
}

fn without_samples() -> RDecodedFrame {
    packet(Vec::new(), 0).result.frames.remove(0)
}

/// The gains two fixed channels are left with by each frame: each keeps its
/// own until an update states another.
fn fixed_gains(stream: &[DecodedPacket]) -> Vec<[i8; 2]> {
    let mut gains = [0; 2];
    let frames = stream.iter().flat_map(|p| p.result.frames.iter());
    frames
        .map(|frame| {
            for gain in frame.metadata.iter().flat_map(|m| m.channel_gains.iter()) {
                gains[gain.channel as usize] = gain.gain_db;
            }
            gains
        })
        .collect()
}

/// The fixed channels play as without the curves, however the stream states
/// their gains: with some payloads or all, or on their own, before or after a
/// payload; in frames that are redrawn, too crowded to be, or without samples;
/// and where the option is turned off.
#[test]
fn fixed_channels_keep_their_own_gains() {
    let mut seed = 11;
    let mut stopped = 0;
    for case in 0..300 {
        let mut pick = |most: u64| (noise(&mut seed) * most as f64) as u64;
        let (frame, by) = ([480, BLOCK, 4096, 8192][case % 4], pick(2) * 900);
        let length = 300_000 / frame * frame;
        // One frame has too many payloads.
        let crowded = |p: &Payload| p.at / frame == 100_000 / frame;
        let mut payloads = walked(length, BLOCK, [BLOCK, BLOCK / 2][case % 2]);
        payloads.retain(|p| !crowded(p));
        payloads.extend(walked(length, 240, 120).into_iter().filter(crowded));
        payloads.sort_by_key(|p| p.at);
        let mut stream = ahead(&payloads, length, frame, by);
        // How often, out of ten, a payload states gains and a frame has some of
        // their own.
        let (with, apart) = ([0, 0, 1, 5, 10][pick(5) as usize], pick(4));
        let gains = |level: u64| {
            RVec::from(vec![RChannelGain {
                channel: level as u32 % 2,
                gain_db: -(level as i8),
            }])
        };
        for (index, packet) in stream.iter_mut().enumerate() {
            let metadata = &mut packet.result.frames[0].metadata;
            for meta in metadata.iter_mut() {
                meta.channel_gains = match pick(10) < with {
                    true => gains(pick(100)),
                    false => RVec::new(),
                };
            }
            if pick(10) < apart {
                let alone = RMetadataFrame {
                    events: RVec::new(),
                    object_channels: RVec::new(),
                    channel_gains: gains(pick(100)),
                    name_updates: RVec::new(),
                    sample_pos: 5_000 + index as u64 * frame,
                    ramp_duration: 0,
                };
                metadata.insert(pick(metadata.len() as u64 + 1) as usize, alone);
            }
            // A frame without samples before it, which has its gains.
            if pick(3) == 0 {
                let mut empty = without_samples();
                let frames = &mut packet.result.frames;
                let alone = |meta: &RMetadataFrame| meta.events.is_empty();
                if let Some(at) = frames[0].metadata.iter().position(alone) {
                    empty.metadata.push(frames[0].metadata.remove(at));
                }
                frames.insert(0, empty);
            }
        }
        let stated = fixed_gains(&stream);
        // Redrawn to somewhere in the stream, and as it is from there on.
        let mut curves = ObjectCurves::default();
        let stop = 20 + pick(stream.len() as u64 - 20) as usize;
        let ahead = (AHEAD / frame) as usize + 1;
        stream[..ahead]
            .iter()
            .for_each(|packet| curves.note(packet));
        for index in 0..=stop {
            if let Some(packet) = stream.get(index + ahead) {
                curves.note(packet);
            }
            let packet = &mut stream[index];
            if index < stop {
                release(&mut curves, packet);
                continue;
            }
            let updates = |packet: &DecodedPacket| {
                let frames = packet.result.frames.iter();
                frames.map(|frame| frame.metadata.len()).sum::<usize>()
            };
            let before = updates(packet);
            assert!(curves.stop(packet, &DECLARED));
            stopped += updates(packet) - before;
        }
        for (index, (stated, played)) in stated.iter().zip(fixed_gains(&stream)).enumerate() {
            assert_eq!(
                *stated, played,
                "case {case}, frame {index}, stopped at {stop}"
            );
        }
    }
    assert!(stopped > 50, "{stopped} given back");
}

/// Values, each with the date it is stated for.
type Dated<T> = Vec<(u64, T)>;

/// What the renderer is told of object `id`, each time that changes: its gain
/// and where it is sent. An update waits for its date, among those of the
/// frames before and after.
fn told(stream: &[DecodedPacket], id: u32) -> (Dated<i8>, Dated<Place>) {
    let mut start = 0;
    let mut updates: Vec<(u64, &REvent)> = Vec::new();
    for frame in stream.iter().flat_map(|p| p.result.frames.iter()) {
        for meta in frame.metadata.iter() {
            let events = meta.events.iter().filter(|event| event.id == id);
            updates.extend(events.map(|e| (start + (e.sample_pos - meta.sample_pos), e)));
        }
        start += u64::from(frame.sample_count);
    }
    updates.sort_by_key(|&(at, _)| at);
    let (mut gains, mut places) = (Vec::new(), Vec::new());
    for (index, &(at, event)) in updates.iter().enumerate() {
        let place = event.has_pos.then(|| {
            let ([x, y, z], [w, d, h]) = (event.pos, event.size);
            places.push((at, [x, y, z, w, d, h]));
        });
        let _ = place;
        gains.push((at, event.gain_db));
        // Only the last one of a sample is heard.
        if updates.get(index + 1).is_some_and(|next| next.0 == at) {
            gains.pop();
            if places.last().is_some_and(|place| place.0 == at) && updates[index + 1].1.has_pos {
                places.pop();
            }
        }
    }
    gains.dedup_by_key(|gain| gain.1);
    places.dedup_by_key(|place| place.1);
    (gains, places)
}

/// Where an object is sent, of `places`, from `since` on.
fn after(places: &[(u64, Place)], since: u64) -> Vec<(u64, Place)> {
    let first = places.partition_point(|place| place.0 <= since);
    let mut after = places[first.saturating_sub(1)..].to_vec();
    after[0].0 = since;
    after
}

/// Objects keep the gains the stream states, and once given back the places
/// too, whatever frames without samples state in between: where the option is
/// turned off, in the same packet or in others, and where it is turned on
/// again before a sample was played.
#[test]
fn objects_keep_what_is_stated_where_the_curves_stop() {
    let mut seed = 23;
    let (mut stopped, mut resumed) = (0, 0);
    for case in 0..200 {
        let mut pick = |most: u64| (noise(&mut seed) * most as f64) as u64;
        let (frame, by) = ([480, BLOCK, 4096][case % 3], pick(2) * 900);
        let length = 200_000 / frame * frame;
        let mut payloads = walked(length, BLOCK, [BLOCK, BLOCK / 2][case % 2]);
        // Two more objects, stated now and then, with a place or without.
        let others = |pick: &mut dyn FnMut(u64) -> u64, often: u64| {
            let mut events = Vec::new();
            for id in 1..3 {
                if pick(10) < often {
                    let mut event = event(id, [pick(3) as f64 / 2.0, 0.5, 0.0]);
                    event.gain_db = [0, -3, -20, i8::MIN][pick(4) as usize];
                    event.has_pos = pick(3) > 0;
                    events.push(event);
                }
            }
            events
        };
        for (index, payload) in payloads.iter_mut().enumerate() {
            payload.events[0].gain_db = -(pick(3) as i8);
            let often = if index == 0 {
                10
            } else {
                [0, 1, 5][case % 5 % 3]
            };
            let mut more = others(&mut pick, often);
            if index == 0 {
                more.iter_mut().for_each(|event| event.has_pos = true);
            }
            for event in &mut more {
                event.ramp_duration = payload.ramp;
            }
            payload.events.extend(more);
        }
        let mut stream = Vec::new();
        for (index, mut played) in ahead(&payloads, length, frame, by).into_iter().enumerate() {
            // Frames without samples before it, in its packet or their own.
            // (The first one has what is stated before `by`.)
            for _ in 0..pick(6).saturating_sub(if index == 0 { 6 } else { 3 }) {
                let mut events = others(&mut pick, 6);
                if pick(2) == 0 {
                    // The walker is silenced where it is, or seldom, elsewhere.
                    let at = index as u64 * frame + by;
                    let last = payloads.partition_point(|p| p.at <= at) as u64 - 1;
                    let from = if pick(20) == 0 { pick(last + 1) } else { last };
                    let mut walker = payloads[from as usize].events[0].clone();
                    walker.gain_db = i8::MIN;
                    walker.has_pos = from != last || pick(2) == 0;
                    events.push(walker);
                }
                let clock = 5_000 + index as u64 * frame;
                for event in &mut events {
                    event.sample_pos = clock + by;
                    event.ramp_duration = payloads[0].ramp;
                }
                let alone = RMetadataFrame {
                    events: events.into(),
                    object_channels: RVec::new(),
                    channel_gains: RVec::new(),
                    name_updates: RVec::new(),
                    sample_pos: clock,
                    ramp_duration: 0,
                };
                let empty = packet(vec![alone], 0);
                if pick(2) == 0 {
                    stream.push(empty);
                } else {
                    let frames = &mut played.result.frames;
                    frames.insert(0, empty.result.frames.into_iter().next().unwrap());
                }
            }
            stream.push(played);
        }
        let stated: Vec<_> = (0..3).map(|id| told(&stream, id)).collect();
        let mut curves = ObjectCurves::default();
        stream.iter().for_each(|packet| curves.note(packet));
        // Turned off at one packet, and for some of the cases on again.
        let mut off = stream.len() / 3 + pick(stream.len() as u64 / 3) as usize;
        if case % 2 == 0 {
            let silent = |packet: &DecodedPacket| self::length(packet) == 0;
            off += stream[off..].iter().position(silent).unwrap_or(0);
        }
        let on = off + 1 + pick(2) as usize;
        let mut given_back = None;
        let mut start = 0;
        for (index, packet) in stream.iter_mut().enumerate() {
            if given_back.is_some() {
                break;
            }
            if index < off || (case % 2 == 0 && index >= on) {
                resumed += usize::from(index == on);
                release(&mut curves, packet);
            } else {
                let at_work = curves.curves.iter().any(|curve| curve.drawn);
                let last = curves.last_knot;
                if curves.stop(packet, &DECLARED) {
                    stopped += usize::from(at_work);
                    given_back = Some(start.max(last));
                }
            }
            start += self::length(packet);
        }
        for (id, stated) in stated.iter().enumerate() {
            let played = told(&stream, id as u32);
            assert_eq!(
                stated.0, played.0,
                "case {case}: gains of {id}, off at {off}"
            );
            let Some(since) = given_back else {
                continue;
            };
            assert_eq!(
                after(&stated.1, since),
                after(&played.1, since),
                "case {case}: places of {id}"
            );
        }
    }
    assert!(stopped > 30 && resumed > 40, "{stopped} {resumed}");
}

/// An object sent elsewhere by the packet the curves stop at is not sent back,
/// nor another given its gain back: by a frame without samples or by an update
/// that comes before the one that gives the objects back.
#[test]
fn a_stop_takes_nothing_of_its_own_packet_back() {
    let length = 100 * BLOCK;
    let mut payloads = walked(length, BLOCK, BLOCK);
    let mut still = event(1, [0.5, 0.5, 0.0]);
    payloads[0].events.push(still.clone());
    still.gain_db = i8::MIN;
    let mut gone = event(0, [-1.0, 1.0, 0.0]);
    gone.gain_db = -20;
    // (Payloads that come two frames ahead: the last knot is still to come.)
    for (silent, date, by) in [(true, 0, 900), (true, 0, 2000), (false, 500, 2000)] {
        let mut given_back = 0;
        for at in 40..90 {
            let mut stream = ahead(&payloads, length, BLOCK, by);
            let mut stated = ahead(&payloads, length, BLOCK, by);
            let mut curves = ObjectCurves::default();
            stream[..at + 1]
                .iter()
                .for_each(|packet| curves.note(packet));
            stream[..at]
                .iter_mut()
                .for_each(|packet| release(&mut curves, packet));
            // It has not been noted: the option was off when it came in.
            let clock = 5_000 + at as u64 * BLOCK;
            let mut events = vec![gone.clone(), still.clone()];
            events.iter_mut().for_each(|e| e.sample_pos = clock + date);
            let sent = || RMetadataFrame {
                events: events.clone().into(),
                object_channels: RVec::new(),
                channel_gains: RVec::new(),
                name_updates: RVec::new(),
                sample_pos: clock,
                ramp_duration: 0,
            };
            for stream in [&mut stream, &mut stated] {
                let sent = sent();
                let frames = &mut stream[at].result.frames;
                if silent {
                    let empty = packet(vec![sent], 0).result.frames.remove(0);
                    frames.insert(0, empty);
                    // Nothing sends the walker on in this packet.
                    frames[1].metadata.clear();
                } else {
                    frames[0].metadata.insert(0, sent);
                }
            }
            let before = events_in(&stream[at]);
            let since = (at as u64 * BLOCK).max(curves.last_knot);
            assert!(curves.stop(&mut stream[at], &DECLARED));
            given_back += usize::from(events_in(&stream[at]) > before);
            for id in 0..2 {
                let (stated, played) = (told(&stated, id), told(&stream, id));
                let case = format!("{silent} {date} {by}, stopped at {at}: {id}");
                assert_eq!(stated.0, played.0, "{case}");
                assert_eq!(after(&stated.1, since), after(&played.1, since), "{case}");
            }
        }
        assert!(given_back > 20, "{given_back}");
    }
}

/// How many updates there are in `packet`.
fn events_in(packet: &DecodedPacket) -> usize {
    let frames = packet.result.frames.iter();
    frames.map(|frame| frame.metadata.len()).sum()
}

/// An object stated out of the order of its dates, its gain and its place
/// together or apart, keeps each until the date of the next: no update added
/// for the one that moves beside it takes it back, nor brings it forward, with
/// the option on or turned off somewhere.
#[test]
fn what_is_dated_out_of_order_is_neither_undone_nor_brought_forward() {
    let mut added = 0;
    // (The last ones catch what the first do not.)
    for case in (0..600).chain([8495, 37007, 45662, 49949]) {
        let mut seed = (case as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut pick = |most: u64| (noise(&mut seed) * most as f64) as u64;
        let length = 120 * BLOCK;
        let mut payloads = walked(length, 3 * BLOCK, BLOCK);
        payloads[0].events.push(event(1, [0.5, 0.5, 0.0]));
        payloads[0].events.push(event(2, [0.5, 0.5, 0.0]));
        let mut stream = packets(&payloads, length, BLOCK);
        let most = [600, BLOCK, 4000][case % 3];
        let seldom = [3, 5, 12][case / 3 % 3];
        for (index, packet) in stream.iter_mut().enumerate().skip(1) {
            if pick(seldom) > 0 {
                continue;
            }
            let clock = 5_000 + index as u64 * BLOCK;
            // One of them or both, each for its own date.
            let mut beside = Vec::new();
            for id in 1 + pick(2) as u32..3 {
                let mut event = event(id, [pick(3) as f64 / 2.0, 0.5, 0.0]);
                event.has_pos = pick(2) == 0;
                event.gain_db = -(pick(100) as i8);
                event.sample_pos = clock + pick(most);
                beside.push(event);
            }
            let alone = RMetadataFrame {
                events: beside.into(),
                object_channels: RVec::new(),
                channel_gains: RVec::new(),
                name_updates: RVec::new(),
                sample_pos: clock,
                ramp_duration: 0,
            };
            let metadata = &mut packet.result.frames[0].metadata;
            metadata.insert(pick(metadata.len() as u64 + 1) as usize, alone);
            if case % 2 == 1 && pick(3) == 0 {
                // Too much for a frame: it is left as it is.
                let mut walker = payloads[index / 3].events[0].clone();
                walker.has_pos = false;
                walker.sample_pos = clock;
                for _ in 0..MADE {
                    let events = vec![walker.clone()].into();
                    metadata.push(RMetadataFrame {
                        events,
                        object_channels: RVec::new(),
                        channel_gains: RVec::new(),
                        name_updates: RVec::new(),
                        sample_pos: clock,
                        ramp_duration: 0,
                    });
                }
            }
        }
        let stated = [1, 2].map(|id| told(&stream, id));
        let updates = |stream: &[DecodedPacket]| stream.iter().map(events_in).sum::<usize>();
        let before = updates(&stream);
        let stop = (pick(2) == 0).then(|| 40 + pick(60) as usize);
        let mut curves = ObjectCurves::default();
        stream[..16].iter().for_each(|packet| curves.note(packet));
        for index in 0..stop.unwrap_or(stream.len()) {
            if let Some(packet) = stream.get(index + 16) {
                curves.note(packet);
            }
            release(&mut curves, &mut stream[index]);
        }
        if let Some(stop) = stop {
            assert!(curves.stop(&mut stream[stop], &DECLARED));
        }
        let played = [1, 2].map(|id| told(&stream, id));
        assert_eq!(stated, played, "case {case}, stopped at {stop:?}");
        added += updates(&stream) - before;
    }
    assert!(added > 1000, "{added}");
}

/// A stream may go on without a sample for as long as it likes, whatever its
/// frames state and for when, with a frame that has some now and then: what is
/// kept of it is bounded, and movements are drawn again after it.
#[test]
fn what_is_kept_of_a_stream_without_samples_is_bounded() {
    let mut seed = 0x9E37_79B9_7F4A_7C15;
    for case in 0..24 {
        let mut pick = |most: u64| (noise(&mut seed) * most as f64) as u64;
        let mut curves = ObjectCurves::default();
        // Frames without samples only; then one in so many has some.
        let some = [u64::MAX, 40, 4][case % 3];
        let mut after = 0;
        let mut frames = |curves: &mut ObjectCurves, index: u64| {
            let samples = if index % some == some - 1 { 480 } else { 0 };
            let clock = 5_000;
            let mut metadata = Vec::new();
            for _ in 0..[1, 1, 12][case / 3 % 3] {
                let mut events = Vec::new();
                for id in 0..1 + pick(3) as u32 {
                    let mut event = event(id, [pick(31) as f64 / 31.0, 0.0, 0.0]);
                    // For the same date, or later and later, or any.
                    after += pick(20);
                    event.sample_pos = clock
                        + match case / 9 {
                            0 => 240,
                            1 => after % 40_000,
                            _ => pick(40_000),
                        };
                    event.ramp_duration = BLOCK as u32;
                    events.push(event);
                }
                if case % 2 == 0 {
                    let date = events[0].sample_pos;
                    events.iter_mut().for_each(|event| event.sample_pos = date);
                }
                metadata.push(RMetadataFrame {
                    events: events.into(),
                    object_channels: RVec::new(),
                    channel_gains: RVec::new(),
                    name_updates: RVec::new(),
                    sample_pos: clock,
                    ramp_duration: 0,
                });
            }
            let mut packet = packet(metadata, samples);
            curves.note(&packet);
            release(curves, &mut packet);
            let ObjectCurves { paths, .. } = &*curves;
            let kept = [
                curves.breaks.len(),
                curves.to_come.len(),
                curves.added.len(),
                paths.tracks.len(),
            ];
            assert!(kept.iter().all(|&kept| kept <= 32), "{case}: {kept:?}");
            let corners = paths.corners.len().max(paths.starts.len());
            assert!(corners <= 700, "case {case}: {corners} corners");
        };
        for index in 0..4000 {
            frames(&mut curves, index);
        }
        let length = 200 * BLOCK;
        let mut stream = packets(&walked(length, BLOCK, BLOCK), length, BLOCK);
        let stated = events(&stream);
        stream[..16].iter().for_each(|packet| curves.note(packet));
        for index in 0..stream.len() {
            if let Some(packet) = stream.get(index + 16) {
                curves.note(packet);
            }
            release(&mut curves, &mut stream[index]);
        }
        assert_ne!(events(&stream), stated, "case {case}: nothing is drawn");
    }
}

/// More updates than there is room to date leave the frames as they are only
/// until they are released, whatever the stream goes on stating.
#[test]
fn a_burst_of_updates_stops_the_drawing_for_a_while_only() {
    for (many, most) in [(100, false), (1500, true), (5000, true)] {
        let mut stream = packets(&encoded(300, &[&walk]), 300 * BLOCK, BLOCK);
        for packet in &mut stream[60..80] {
            let metadata = &mut packet.result.frames[0].metadata;
            let Some(first) = metadata.first() else {
                continue;
            };
            let (events, sample_pos) = (first.events.clone(), first.sample_pos);
            let again = || RMetadataFrame {
                events: events.clone(),
                object_channels: RVec::new(),
                channel_gains: RVec::new(),
                name_updates: RVec::new(),
                sample_pos,
                ramp_duration: 0,
            };
            metadata.extend((1..many).map(|_| again()));
        }
        let stated = events(&stream);
        let mut curves = ObjectCurves::default();
        let mut past = false;
        stream[..16].iter().for_each(|packet| curves.note(packet));
        for index in 0..stream.len() {
            if let Some(packet) = stream.get(index + 16) {
                curves.note(packet);
            }
            // Each one is still known of, or counted.
            let held = &stream[index..stream.len().min(index + 17)];
            let frames = held.iter().map(|packet| &packet.result.frames[0]);
            let held: usize = frames.map(|frame| dates(frame, 0, 48_000).count()).sum();
            assert_eq!(curves.to_come.len() + curves.uncounted, held, "{index}");
            assert!(curves.to_come.len() <= MAX_TO_COME);
            past |= curves.uncounted > 0;
            release(&mut curves, &mut stream[index]);
        }
        assert_eq!(past, most, "{many}");
        assert_eq!((curves.to_come.len(), curves.uncounted), (0, 0));
        assert_ne!(
            events(&stream[100..]),
            stated[100..],
            "{many}: nothing is drawn"
        );
        let (still, _) = gait(&stream, 0, 0, 4.0, 6.0);
        assert!(still < 0.05, "{many}: {still}");
    }
}

/// What was before a cut changes nothing after it.
#[test]
fn nothing_crosses_a_new_segment_or_a_reset() {
    let blocks = 150;
    let length = blocks * BLOCK;
    let back = |t: f64| [0.8 - t * 0.2, 0.3, 0.0];
    let second = || packets(&encoded(blocks, &[&back]), length, BLOCK);
    let alone = curved(second());
    type Cut = fn(&mut DecodedPacket);
    let cuts: [Cut; 2] = [
        |p| p.result.frames[0].is_new_segment = true,
        |p| p.result.did_reset = true,
    ];
    for cut in cuts {
        let mut stream = packets(&encoded(blocks, &[&walk]), length, BLOCK);
        let mut second = second();
        cut(&mut second[0]);
        stream.extend(second);
        let stated: Vec<_> = heard(&stream, 0);
        let drawn = curved(stream);
        let after = heard(&drawn[blocks as usize..], 0);
        for (index, (a, b)) in after.iter().zip(&heard(&alone, 0)).enumerate() {
            for (a, b) in a.0.iter().zip(b.0) {
                assert!((a - b).abs() < 1e-9, "{a} for {b} at {index}");
            }
        }
        // And the first part ends where the stream has it.
        let last = (length / LOOK) as usize - 1;
        let off = (heard(&drawn, 0)[last].0[0] - stated[last].0[0]).abs() / GRID[0];
        assert!(off < 0.05, "{off}");
    }
}

/// Wherever a cut falls in a movement, nothing is told of the objects after it
/// that the stream does not say, and they are not taken across it before.
#[test]
fn a_cut_anywhere_is_never_crossed() {
    type Cut = fn(&mut DecodedPacket);
    let cuts: [Cut; 3] = [
        |p| p.result.frames[0].is_new_segment = true,
        |p| p.result.did_reset = true,
        |p| p.result.frames[0].sampling_frequency = 44_100,
    ];
    const FRAME: u64 = 40;
    let first = encoded(75, &[&walk]);
    // One that states nothing, and one that starts elsewhere at once.
    let elsewhere = |_: f64| [0.5, 0.3, 0.0];
    let seconds = [Vec::new(), encoded(20, &[&elsewhere])];
    for cut in cuts {
        for second in &seconds {
            for at in (40 * BLOCK / FRAME..45 * BLOCK / FRAME).step_by(7) {
                let whole = || {
                    let mut stream = packets(&first, at * FRAME, FRAME);
                    stream.extend(packets(second, 20 * BLOCK, FRAME));
                    cut(&mut stream[at as usize]);
                    stream
                };
                let stated = whole();
                let drawn = curved(whole());
                let after = at as usize;
                assert_eq!(events(&stated[after..]), events(&drawn[after..]), "{at}");
                let off = furthest(&stated[..after], &drawn[..after], 0);
                assert!(off <= REACH, "{off} steps off before a cut at {at}");
                let last = |stream| heard(stream, 0).last().unwrap().0[0];
                let off = (last(&drawn[..after]) - last(&stated[..after])).abs() / GRID[0];
                assert!(off < 0.1, "{off} steps off at a cut at {at}");
            }
        }
    }
}

/// The gains of the fixed channels are a segment's own.
#[test]
fn a_segment_does_not_take_the_gains_of_the_last_one() {
    let blocks = 60;
    let part = || packets(&encoded(blocks, &[&walk]), blocks * BLOCK, BLOCK);
    let (mut stream, mut second) = (part(), part());
    second[0].result.frames[0].is_new_segment = true;
    for packet in &mut second {
        for meta in packet.result.frames[0].metadata.iter_mut() {
            meta.channel_gains.clear();
        }
    }
    let stated = events(&second).len();
    stream.extend(second);
    let drawn = curved(stream);
    let second = &drawn[blocks as usize..];
    assert!(events(second).len() > stated, "nothing is drawn");
    let metadata = second
        .iter()
        .flat_map(|p| p.result.frames[0].metadata.iter());
    assert!(
        metadata
            .into_iter()
            .all(|meta| meta.channel_gains.is_empty())
    );
}

/// A payload may be carried by a frame before the one it is dated in, and by
/// mistake after one dated later.
#[test]
fn payloads_dated_past_their_frame_are_followed() {
    let payloads = encoded(200, &[&walk]);
    let length = 200 * BLOCK;
    let early = |swap: bool| {
        let mut stream = packets(&payloads, length, BLOCK);
        let shifted = |stream: &mut Vec<DecodedPacket>, index: usize, by: u64| {
            let mut metadata = std::mem::take(&mut stream[index].result.frames[0].metadata);
            for meta in metadata.iter_mut() {
                meta.sample_pos -= BLOCK;
                meta.events[0].sample_pos += by;
            }
            metadata
        };
        let mut again = packets(&payloads, length, BLOCK);
        for index in 1..stream.len() {
            let mut metadata = shifted(&mut stream, index, 700);
            if swap && index % 5 == 0 {
                metadata.extend(shifted(&mut again, index, 100));
                metadata.extend(shifted(&mut again, index - 1, 0));
            }
            stream[index - 1].result.frames[0].metadata = metadata;
        }
        stream
    };
    // Out of order, they only have to be survived.
    curved(early(true));
    // Stopped anywhere, what is on its way from the frame before is not where
    // the object stays.
    assert!(events(&curved(early(false))).len() > events(&early(false)).len());
    for at in 60..80usize {
        let mut curves = ObjectCurves::default();
        let mut stream = early(false);
        for packet in &stream[..at + 20] {
            curves.note(packet);
        }
        for packet in &mut stream[..at] {
            release(&mut curves, packet);
        }
        assert!(curves.stop(&mut stream[at], &DECLARED));
        let last = |stream: &[DecodedPacket]| {
            let due = stream.iter().enumerate().flat_map(|(index, packet)| {
                let metas = packet.result.frames[0].metadata.iter();
                metas.flat_map(move |meta| {
                    let start = index as u64 * BLOCK;
                    let dated = move |e: &REvent| (start + (e.sample_pos - meta.sample_pos), e.pos);
                    meta.events.iter().map(dated)
                })
            });
            due.max_by_key(|due| due.0).unwrap()
        };
        let (when, place) = last(&stream[..=at]);
        let stated = early(false);
        assert_eq!(
            place,
            last(&stated[..=at]).1,
            "stopped at {at}, last at {when}"
        );
    }
}

/// How many updates of an object the renderer has to hold for later in each
/// frame, at most: event by event, as it takes them in.
fn held(stream: &[DecodedPacket]) -> Vec<usize> {
    let (mut start, mut held) = (0, Vec::new());
    let frames = stream.iter().flat_map(|p| p.result.frames.iter());
    frames
        .map(|frame| {
            for meta in frame.metadata.iter() {
                let date = |e: &REvent| (e.id, start + (e.sample_pos - meta.sample_pos));
                held.extend(meta.events.iter().map(date));
            }
            held.retain(|&(_, at)| at > start);
            start += u64::from(frame.sample_count);
            let of = |id| held.iter().filter(|held| held.0 == id).count();
            (0..3).map(of).max().unwrap()
        })
        .collect()
}

/// `payloads` in the frames that play so many samples before they are due.
fn ahead(payloads: &[Payload], length: u64, frame: u64, by: u64) -> Vec<DecodedPacket> {
    let mut stream = packets(&[], length, frame);
    for payload in payloads {
        let index = payload.at.saturating_sub(by) / frame;
        let mut one = packets(std::slice::from_ref(payload), length, frame);
        let mut meta = one[(payload.at / frame) as usize].result.frames[0]
            .metadata
            .remove(0);
        meta.sample_pos -= (payload.at / frame - index) * frame;
        stream[index as usize].result.frames[0].metadata.push(meta);
    }
    stream
}

/// `stream` redrawn, all that is held played out each time another so many
/// packets have come, as before a gap.
fn curved_in_parts(mut stream: Vec<DecodedPacket>, part: usize) -> Vec<DecodedPacket> {
    let mut curves = ObjectCurves::default();
    for part in stream.chunks_mut(part) {
        part.iter().for_each(|packet| curves.note(packet));
        part.iter_mut()
            .for_each(|packet| release(&mut curves, packet));
    }
    stream
}

/// In no frame does the renderer have more to hold than the stream gives it,
/// but for the eight updates it can hold. Returns whether anything is redrawn.
fn holdable(stream: impl Fn() -> Vec<DecodedPacket>, case: &str) -> bool {
    let (stated, drawn) = (stream(), curved(stream()));
    for drawn in [&drawn, &curved_in_parts(stream(), 30)] {
        let frames = held(&stated).into_iter().zip(held(drawn));
        for (index, (before, after)) in frames.enumerate() {
            assert!(
                after <= before.max(HELD),
                "{after} for {before} in frame {index}: {case}"
            );
        }
    }
    events(&stated) != events(&drawn)
}

/// The renderer holds eight updates of an object for later, and plays the
/// first at once when there are more. However close the payloads and the ends
/// of their ramps, however long the frames and however far ahead of its time a
/// payload comes, a stream it can hold is one it can hold redrawn; and one
/// there is room to redraw is redrawn.
#[test]
fn a_frame_gets_no_more_updates_than_the_renderer_holds() {
    let (mut redrawn, mut left) = (0, 0);
    for every in [480, 960, BLOCK, 2 * BLOCK] {
        for ramp in [every / 2, every] {
            for frame in [480, 1024, 4096, 5760, 8192, 12_000, 16_384] {
                for by in [0, 700, 2600] {
                    let length = 480_000 / frame * frame;
                    let payloads = walked(length, every, ramp);
                    let case = format!("every {every} over {ramp}, frames of {frame}, {by} ahead");
                    let is_redrawn = holdable(|| ahead(&payloads, length, frame, by), &case);
                    if every >= 960 && frame + by <= 1800 || every >= BLOCK && frame + by <= 4096 {
                        assert!(is_redrawn, "{case}");
                    }
                    *(if is_redrawn { &mut redrawn } else { &mut left }) += 1;
                }
            }
        }
    }
    assert!(redrawn > 50 && left > 20, "{redrawn} redrawn, {left} left");
}

/// Nor when a payload states one object several times.
#[test]
fn an_object_stated_again_and_again_is_counted_as_often() {
    const FRAME: u64 = 4096;
    let mut payloads = encoded(400, &[&walk]);
    let crowded = 60 * FRAME;
    payloads.retain(|p| p.at + BLOCK <= crowded || p.at >= crowded + FRAME);
    let of = |part: u64| REvent {
        sample_pos: part * 256,
        ramp_duration: 256,
        ..event(
            0,
            rounded(walk((crowded + part * 256) as f64 / f64::from(RATE))),
        )
    };
    payloads.push(Payload {
        at: crowded + 2048,
        ramp: 256,
        events: (0..8).map(of).collect(),
    });
    payloads.sort_by_key(|p| p.at);
    for by in [0, 700, 3000] {
        assert!(holdable(
            || ahead(&payloads, 150 * FRAME, FRAME, by),
            &format!("{by} ahead")
        ));
    }
}

/// Payloads that state one object each are followed, but for more of them in a
/// frame than there is memory kept for.
#[test]
fn a_payload_an_object_is_followed_up_to_a_point() {
    for (objects, is_redrawn) in [(1, true), (12, true), (20, false)] {
        let mut apart = Vec::new();
        for payload in encoded(200, &vec![&walk as &dyn Fn(f64) -> [f64; 3]; objects]) {
            apart.extend(payload.events.iter().map(|event| Payload {
                events: vec![event.clone()],
                ..payload
            }));
        }
        let stream = || packets(&apart, 200 * BLOCK, BLOCK);
        let redrawn = events(&stream()) != events(&curved(stream()));
        assert_eq!(redrawn, is_redrawn, "{objects} objects");
    }
}

/// Nor when payloads come closer or further apart from one frame to the next:
/// what is added for a later frame leaves room for its own.
#[test]
fn updates_added_ahead_leave_room_for_the_next_frames() {
    let mut redrawn = 0;
    for frame in [3072, 3360] {
        // One frame's worth of close payloads, in a stream of spaced ones.
        let mut payloads = walked(100 * frame, 1680, 840);
        let from = 50 * frame + 2600;
        payloads.retain(|p| !(from..from + frame).contains(&p.at));
        let mut close = walked(100 * frame, 480, 240);
        close.retain(|p| (from..from + frame).contains(&p.at));
        payloads.append(&mut close);
        payloads.sort_by_key(|p| p.at);
        let stream = || ahead(&payloads, 100 * frame, frame, 2600);
        redrawn += usize::from(holdable(stream, &format!("frames of {frame}")));
    }
    let mut seed = 7;
    for case in 0..300 {
        let mut pick = |most: u64| (noise(&mut seed) * most as f64) as u64;
        let frame = [480, 1024, 1536, 2048, 3072, 3360, 4608][pick(7).min(6) as usize];
        let by = pick(4000);
        let length = 288_000 / frame * frame;
        let (mut at, mut spacing) = (0, BLOCK);
        let mut payloads = Vec::new();
        while at < length {
            if pick(12) == 0 {
                spacing = 200 + pick(3000);
            }
            let ramp = (spacing / (1 + pick(3))) as u32;
            let there = |t: f64| rounded(walk(t / f64::from(RATE)));
            let mut events = vec![event(0, there(at as f64)), event(1, there(at as f64 + 9e4))];
            events[0].ramp_duration = ramp;
            // In some, now and then, several for one object.
            for part in 1..pick(120).saturating_sub(105 + 15 * u64::from(case % 3 > 0)) {
                let sample_pos = part * (spacing / 16).max(1);
                events.push(REvent {
                    sample_pos,
                    ..events[0].clone()
                });
            }
            // Not together, they are not followed.
            events[1].ramp_duration = ramp / (1 + u32::from(pick(40) == 0));
            payloads.push(Payload { at, ramp, events });
            at += spacing;
        }
        let case = format!("case {case}, frames of {frame}, {by} ahead");
        redrawn += usize::from(holdable(|| ahead(&payloads, length, frame, by), &case));
    }
    assert!(redrawn > 200, "{redrawn} redrawn");
}

/// One frame with too many updates is played as stated, from its first sample:
/// the objects are given back there, and drawn again later.
#[test]
fn a_crowded_frame_is_left_alone() {
    const FRAME: u64 = 4 * BLOCK;
    let crowded = 60 * FRAME;
    let mut payloads = walked(crowded, BLOCK, BLOCK);
    payloads.extend(walked(FRAME, 480, 240).into_iter().map(|p| Payload {
        at: p.at + crowded,
        ..p
    }));
    let place = |payload: &mut Payload| {
        payload.events[0].pos = rounded(walk(payload.at as f64 / f64::from(RATE) % 12.0))
    };
    payloads.extend(
        walked(60 * FRAME, BLOCK, BLOCK)
            .into_iter()
            .map(|p| Payload {
                at: p.at + crowded + FRAME,
                ..p
            }),
    );
    payloads.iter_mut().for_each(place);
    let length = 121 * FRAME;
    let stated = packets(&payloads, length, FRAME);
    let drawn = curved(packets(&payloads, length, FRAME));
    let at = |stream: &[DecodedPacket], index: usize| events(&stream[index..=index]);
    let own = at(&stated, 60);
    let played = at(&drawn, 60);
    assert_eq!(played[played.len() - own.len() + 1..], own[1..]);
    assert!(played.len() <= own.len() + 1);
    assert_ne!(at(&stated, 59), at(&drawn, 59));
    assert!((61..121).any(|index| at(&stated, index) != at(&drawn, index)));
}

/// Payloads that state the slow walk each time so many samples are over.
fn walked(length: u64, every: u64, ramp: u64) -> Vec<Payload> {
    (0..length / every)
        .map(|index| {
            let at = index * every;
            let mut event = event(0, rounded(walk(at as f64 / f64::from(RATE))));
            event.ramp_duration = ramp as u32;
            Payload {
                at,
                ramp: ramp as u32,
                events: vec![event],
            }
        })
        .collect()
}

/// The updates are the same made of the memory of frames already rendered or
/// not: in short frames and in long ones, which have several, and where a
/// payload leaves an object out and has to be told of it.
#[test]
fn memory_taken_back_changes_nothing_that_is_drawn() {
    let behind = |t: f64| walk(t + 7.0);
    let mut payloads = encoded(400, &[&walk, &behind]);
    for payload in payloads.iter_mut().skip(1).step_by(2) {
        payload.events.remove(0);
    }
    for frame in [40, BLOCK, 3 * BLOCK] {
        let play = |taken_back: bool| {
            let mut curves = ObjectCurves::default();
            let mut stream = packets(&payloads, 400 * BLOCK, frame);
            let ahead = (AHEAD / frame) as usize + 1;
            let mut told = Vec::new();
            for index in 0..stream.len() + ahead {
                if let Some(packet) = stream.get(index) {
                    curves.note(packet);
                }
                if let Some(index) = index.checked_sub(ahead) {
                    release(&mut curves, &mut stream[index]);
                    told.extend(events(&stream[index..=index]));
                    if taken_back {
                        curves.recycle(&mut stream[index].result.frames[0]);
                    }
                }
            }
            told
        };
        let told = play(true);
        assert!(told.len() > 2 * payloads.len(), "{}", told.len());
        assert_eq!(told, play(false), "frames of {frame}");
    }
}

/// A packet with nothing to play does not end the drawing, and one that starts
/// anew has nothing to be given back.
#[test]
fn a_stop_waits_for_a_sample_to_stop_on() {
    let stream = || packets(&encoded(100, &[&walk]), 100 * BLOCK, BLOCK);
    let mut curves = ObjectCurves::default();
    for packet in &stream()[..90] {
        curves.note(packet);
    }
    for packet in &mut stream()[..60] {
        release(&mut curves, packet);
    }
    let mut failed = stream().swap_remove(60);
    failed.result.error_message = "failed".into();
    let mut empty = packet(Vec::new(), 0);
    empty.result.frames.clear();
    for packet in [&mut failed, &mut empty] {
        assert!(!curves.stop(packet, &DECLARED));
    }
    let mut next = stream().swap_remove(60);
    assert!(curves.stop(&mut next, &DECLARED));
    assert_eq!(events(&[next]).len(), events(&stream()[60..61]).len() + 1);
}

/// A renderer that starts again at another rate is told nothing of what was
/// before, noted or not.
#[test]
fn a_stop_at_another_rate_gives_nothing_back() {
    for rate in [RATE, 44_100] {
        let mut stream = packets(&encoded(100, &[&walk]), 100 * BLOCK, BLOCK);
        let mut curves = ObjectCurves::default();
        stream
            .iter()
            .take(60)
            .for_each(|packet| curves.note(packet));
        for packet in &mut stream[..60] {
            release(&mut curves, packet);
        }
        let mut next = packet(Vec::new(), BLOCK as u32);
        next.result.frames[0].sampling_frequency = rate;
        assert!(curves.stop(&mut next, &DECLARED));
        let told = events(&[next]).len();
        assert_eq!(told > 0, rate == RATE, "{told} updates at {rate}");
    }
}

/// A payload that states `ids`, `ahead` samples after its frame starts.
fn stating_at(ids: std::ops::Range<u32>, x: f64, ahead: u64, ramp: u32) -> RMetadataFrame {
    let events = ids.map(|id| REvent {
        sample_pos: ahead,
        ramp_duration: ramp,
        ..event(id, rounded([x, 0.0, 0.0]))
    });
    RMetadataFrame {
        events: events.collect(),
        object_channels: RVec::new(),
        channel_gains: RVec::new(),
        name_updates: RVec::new(),
        sample_pos: 0,
        ramp_duration: ramp,
    }
}

/// Following a stream costs so much at once and no more, whatever a packet
/// says: payloads each dated before the last, and objects sent back and forth
/// before hundreds of corners.
#[test]
fn what_following_costs_is_bounded() {
    let back = (0..2)
        .map(|half| stating_at(128 * half..128 * (half + 1), 0.0, 47_999, 1))
        .chain((0..5000).map(|i| stating_at(0..1, 0.0, 47_998 - i, 1)));
    let forth = (0..300)
        .map(|i| stating_at(0..1, 0.0, 0, 2 * i + 1))
        .chain((0..3000).map(|i| stating_at(0..128, f64::from(i % 2) * 0.5, 0, 1)));
    for payloads in [back.collect::<Vec<_>>(), forth.collect()] {
        let mut curves = ObjectCurves::default();
        curves.note(&packet(payloads, 0));
        // The last one may start with a little left.
        let work = curves.paths.work;
        assert!(
            (WORK_IN_A_ROW / 4..2 * WORK_IN_A_ROW).contains(&work),
            "{work}"
        );
        // What plays covers it.
        curves.note(&packet(Vec::new(), RATE / 10));
        assert_eq!(curves.paths.work, 0);
    }
    // Nor is what little is done past that owed for ever.
    let mut curves = ObjectCurves::default();
    let ids = |half: u32| 128 * half..128 * (half + 1);
    curves.note(&packet(
        (0..2)
            .map(|half| stating_at(ids(half), 0.0, 0, 1))
            .collect(),
        100,
    ));
    let back = (0..40_000).map(|i| stating_at(0..1, 0.0, 47_999 - i, 1));
    curves.note(&packet(back.collect(), 0));
    assert!(
        curves.paths.work > 2 * WORK_IN_A_ROW,
        "{}",
        curves.paths.work
    );
    curves.note(&packet(Vec::new(), RATE / 10));
    assert_eq!(curves.paths.work, 0);
}

/// Where the drawing has cost all it may, payloads that come with no sample to
/// play do not have the objects looked at again and again on their way back.
#[test]
fn payloads_without_samples_cost_no_more_than_the_rest() {
    let moves = |id: usize| move |t: f64| walk(t + id as f64 * 0.1);
    let paths: Vec<_> = (0..64).map(moves).collect();
    let paths: Vec<&dyn Fn(f64) -> [f64; 3]> = paths.iter().map(|p| p as _).collect();
    let mut stream = packets(&encoded(120, &paths), 120 * BLOCK, BLOCK);
    // The first one, on its way as it was.
    let again = stream[79].result.frames[0].metadata[0].events[0].clone();
    let idle = (0..1500).map(|_| {
        let mut meta = stating_at(0..1, 0.0, 0, again.ramp_duration);
        meta.events[0].pos = again.pos;
        packet(vec![meta], 0)
    });
    stream.splice(80..80, idle);
    let mut curves = ObjectCurves::default();
    let (mut most, mut ahead) = (0, 0);
    let mut held = VecDeque::new();
    for packet in stream {
        curves.note(&packet);
        ahead += length(&packet);
        held.push_back(packet);
        while let Some(length) = held.front().map(length)
            && ahead - length >= AHEAD
        {
            ahead -= length;
            release(&mut curves, &mut held.pop_front().unwrap());
            most = most.max(curves.work);
        }
    }
    println!("{most}");
    assert!((WORK_IN_A_ROW..3 * WORK_IN_A_ROW).contains(&most), "{most}");
}

/// The renderer takes in nothing of an object that is not declared: its
/// movement is not redrawn, and no update is added for it.
#[test]
fn an_object_not_declared_is_left_alone() {
    let stream = || packets(&encoded(150, &[&walk, &walk]), 150 * BLOCK, 480);
    let of = |stream: &[DecodedPacket], id: u32| -> Vec<String> {
        let ours = format!("REvent {{ id: {id},");
        let all = events(stream).into_iter();
        all.filter(|event| event.contains(&ours)).collect()
    };
    let payloads = |stream: &[DecodedPacket]| -> usize {
        let frames = stream.iter().map(|packet| &packet.result.frames[0]);
        frames.map(|frame| frame.metadata.len()).sum()
    };
    for declared in [&[][..], &[(1, 1)]] {
        let mut curves = ObjectCurves::default();
        let mut drawn = stream();
        drawn.iter().for_each(|packet| curves.note(packet));
        for packet in &mut drawn {
            curves.release(&mut packet.result.frames[0], declared);
        }
        assert!(!of(&stream(), 0).is_empty());
        assert_eq!(of(&drawn, 0), of(&stream(), 0));
        let left = declared.is_empty();
        assert_eq!(of(&drawn, 1) == of(&stream(), 1), left);
        assert_eq!(payloads(&drawn) == payloads(&stream()), left);
    }
}

/// A frame that states no rate is at the one before it, or at the renderer's.
#[test]
fn a_frame_without_a_rate_is_at_the_one_before_it() {
    let stream = |without: fn(usize) -> bool| {
        let mut stream = packets(&encoded(150, &[&walk]), 150 * BLOCK, 480);
        for (index, packet) in stream.iter_mut().enumerate() {
            if without(index) {
                packet.result.frames[0].sampling_frequency = 0;
            }
        }
        events(&curved_by(&mut ObjectCurves::new(RATE), stream))
    };
    let all = stream(|_| false);
    let untouched = events(&packets(&encoded(150, &[&walk]), 150 * BLOCK, 480));
    assert_ne!(all, untouched);
    assert_eq!(stream(|_| true), all);
    assert_eq!(stream(|index| index % 100 > 50), all);
}

/// At no rate ever known a frame lasts no time: nothing is followed there, nor
/// looked for.
#[test]
fn a_stream_at_no_rate_is_left_alone() {
    let stream = || {
        let mut stream = packets(&encoded(150, &[&walk]), 150 * BLOCK, 480);
        for packet in &mut stream {
            packet.result.frames[0].sampling_frequency = 0;
        }
        stream
    };
    MOST_DRAWN.set(0);
    assert_eq!(events(&curved(stream())), events(&stream()));
    assert_eq!(MOST_DRAWN.get(), 0);
    let mut curves = ObjectCurves::default();
    stream().iter().for_each(|packet| curves.note(packet));
    assert!(curves.paths.tracks.is_empty());
}

/// No stream makes the objects followed, or the time they take, grow.
#[test]
fn objects_without_number_are_not_kept() {
    let mut curves = ObjectCurves::default();
    for round in 0..200u32 {
        let crowd = if round % 3 == 0 { 4000 } else { 100 };
        let events: Vec<REvent> = (0..crowd)
            .map(|i| event(round * 4000 + i, [0.0; 3]))
            .collect();
        let payload = Payload {
            at: 0,
            ramp: BLOCK as u32,
            events,
        };
        for mut packet in packets(&[payload], BLOCK, BLOCK) {
            packet.result.frames[0].is_new_segment = round % 5 == 0;
            curves.note(&packet);
            release(&mut curves, &mut packet);
        }
        assert!(curves.paths.tracks.len() <= 2 * MAX_OBJECTS, "{round}");
        assert!(curves.holders.len() <= 2 * MAX_OBJECTS, "{round}");
        assert!(curves.breaks.len() <= 2, "{round}");
    }
}

/// Turned on in the middle of a stream, the curves know nothing of what the
/// renderer was told before: an update of then, still to come, is neither
/// undone nor brought forward.
#[test]
fn an_update_from_before_the_curves_is_kept() {
    let length = 300 * BLOCK;
    let mut payloads = encoded(300, &[&walk, &|_| [0.5, 0.5, 0.0]]);
    for payload in &mut payloads[1..] {
        payload.events.truncate(1);
    }
    // The second object goes silent long after the frame that says so.
    let by = 20_000;
    let silent = 100 * BLOCK;
    let mut mute = event(1, rounded([0.5, 0.5, 0.0]));
    mute.gain_db = -128;
    let stream = || {
        let mut stream = packets(&payloads, length, BLOCK);
        let from = &mut stream[((silent - by) / BLOCK) as usize].result.frames[0];
        let start = (silent - by) / BLOCK * BLOCK;
        let mut meta = packets(&payloads[..1], BLOCK, BLOCK)[0].result.frames[0]
            .metadata
            .remove(0);
        let mut mute = mute.clone();
        mute.sample_pos = meta.sample_pos + (silent - start);
        meta.events = vec![mute].into();
        from.metadata.push(meta);
        // Said again as it was, before that.
        let again = &mut stream[(silent / BLOCK) as usize - 11].result.frames[0];
        let mut meta = packets(&payloads[..1], BLOCK, BLOCK)[0].result.frames[0]
            .metadata
            .remove(0);
        meta.events.remove(0);
        again.metadata.push(meta);
        stream
    };
    let silent = (silent / BLOCK) as usize;
    let mut redrawn = 0;
    for on in silent - 20..silent + 3 {
        let mut before = stream();
        let after = before.split_off(on);
        let drawn = curved_by(&mut ObjectCurves::joining(RATE, &DECLARED), after);
        // What is due once the option is on, or the curves say, of the
        // second object: in the order of their dates, silence is the last.
        let mut told: Vec<(u64, i8)> = Vec::new();
        let mut start = 0;
        for packet in before.iter().chain(&drawn) {
            let frame = &packet.result.frames[0];
            for meta in frame.metadata.iter() {
                let events = meta.events.iter().filter(|e| e.id == 1);
                told.extend(events.map(|e| (start + (e.sample_pos - meta.sample_pos), e.gain_db)));
            }
            start += BLOCK;
        }
        told.sort_by_key(|&(at, _)| at);
        assert_eq!(told.last().unwrap().1, -128, "on at {on}");
        let stated = events(&stream()[on..]);
        redrawn += usize::from(events(&drawn) != stated);
    }
    assert_eq!(redrawn, 23);
}

/// However many objects move, and however often, drawing them costs so much a
/// frame and a second and no more; those that are not drawn for that are
/// where the stream has them, and at rest all of them are.
#[test]
fn what_drawing_costs_is_bounded() {
    let length = 300 * BLOCK;
    let moves = |id: usize| {
        move |t: f64| -> [f64; 3] {
            let angle = t.min(5.0) * 0.6 + id as f64;
            let height = 0.5 + 0.4 * (1.3 * angle).sin();
            [0.8 * angle.sin(), 0.8 * angle.cos(), height]
        }
    };
    let paths: Vec<_> = (0..MAX_OBJECTS).map(moves).collect();
    let paths: Vec<&dyn Fn(f64) -> [f64; 3]> = paths.iter().map(|p| p as _).collect();
    // In three groups, each with payloads of its own: the more there are, the
    // more often every object is looked at.
    let encoded = encoded(300, &paths);
    let mut payloads = Vec::new();
    for payload in &encoded {
        for group in 0..3 {
            let mut payload = payload.clone();
            payload.at += group * 480;
            payload.events.retain(|e| u64::from(e.id) % 3 == group);
            payloads.push(payload);
        }
    }
    let stream = || packets(&payloads, length, 480);
    let mut curves = ObjectCurves::default();
    let mut held = VecDeque::new();
    let (mut most, mut all, mut drawn) = (0, 0, Vec::new());
    for packet in stream() {
        curves.note(&packet);
        held.push_back(packet);
        if held.len() as u64 > AHEAD / 480 {
            let mut packet = held.pop_front().unwrap();
            let before = curves
                .work
                .saturating_sub(480 * WORK_A_SECOND / u64::from(RATE));
            release(&mut curves, &mut packet);
            all += curves.work - before.min(curves.work);
            most = most.max(curves.work);
            drawn.push(packet);
        }
    }
    println!("{most} in a row, {all} in all");
    // One object may start with a little left.
    assert!(
        (WORK_IN_A_ROW..WORK_IN_A_ROW * 6 / 5).contains(&most),
        "{most}"
    );
    let seconds = drawn.len() as u64 * 480 / u64::from(RATE);
    assert!(all <= WORK_A_SECOND * (seconds + 1), "{all}");
    let stated: Vec<_> = stream().into_iter().take(drawn.len()).collect();
    let mut redrawn = 0;
    for id in [0, 1, 50, 98, 99] {
        let off = furthest(&stated, &drawn, id);
        assert!(off < 0.6, "object {id}: {off} steps");
        redrawn += usize::from(off > 0.1);
        assert_eq!(heard(&drawn, id).last(), heard(&stated, id).last());
    }
    assert!(redrawn > 0);
}

/// After a jump an object sets off from where it landed, not at the speed of
/// the jump.
#[test]
fn a_walk_after_a_jump_does_not_start_with_it() {
    let path = |t: f64| {
        if t < 1.0 {
            [-0.8, 0.0, 0.0]
        } else {
            [(t - 1.0) * 0.33, 0.0, 0.0]
        }
    };
    let drawn = curved(packets(&encoded(100, &[&path]), 100 * BLOCK, BLOCK));
    let drawn = heard(&drawn, 0);
    let from = (1.1 * f64::from(RATE)) as usize / LOOK as usize;
    let block = (BLOCK / LOOK) as usize;
    let steps: Vec<f64> = drawn[from..from + 20 * block]
        .windows(block)
        .map(|w| (w[block - 1].0[0] - w[0].0[0]) / GRID[0])
        .collect();
    let fastest = steps.iter().fold(0.0f64, |a, b| a.max(b.abs()));
    assert!(fastest < 0.8, "{fastest} steps in a block");
}

/// Half a second of a frame at another rate changes nothing before it.
#[test]
fn a_rate_to_come_is_not_the_rate_yet() {
    let stream = || packets(&encoded(150, &[&walk]), 150 * BLOCK, BLOCK);
    let alone = curved(stream());
    for rate in [0, 192_000] {
        let mut stream = stream();
        for packet in &mut stream[100..] {
            packet.result.frames[0].sampling_frequency = rate;
        }
        let drawn = curved(stream);
        // Up to where the break is known of.
        let same = 100 - (AHEAD / BLOCK) as usize - 1;
        assert_eq!(events(&alone[..same]), events(&drawn[..same]));
        let (still, _) = gait(&drawn[..100], 0, 0, 2.0, 3.0);
        assert!(still < 0.05, "{still} at {rate}");
    }
}

/// Noise for paths no scene thinks of.
fn noise(seed: &mut u64) -> f64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed >> 11) as f64 / (1u64 << 53) as f64
}

/// Whatever the stream does, the object stays by its path, in the room, with
/// its own size and gain.
#[test]
fn a_random_stream_keeps_to_its_path() {
    let mut seed = 0x9E37_79B9_7F4A_7C15;
    for _ in 0..if cfg!(debug_assertions) { 8 } else { 400 } {
        let mut payloads = Vec::new();
        let mut at = 0;
        let mut now = [[0.0f64, 0.0, 0.5]; 3];
        let mut drift = [[0.0f64; 3]; 3];
        while at < 300 * BLOCK {
            let ramp = [0, 40, 256, 1536, 1536, 1536, 4000][(noise(&mut seed) * 7.0) as usize];
            let mut events = Vec::new();
            for (id, now) in now.iter_mut().enumerate() {
                for (axis, step) in GRID.iter().enumerate() {
                    if noise(&mut seed) < 0.05 {
                        drift[id][axis] = (noise(&mut seed) - 0.5) * 3.0;
                    }
                    let low = if axis == 2 { 0.0 } else { -1.0 };
                    now[axis] = (now[axis] + drift[id][axis] * step).clamp(low, 1.0);
                }
                if noise(&mut seed) < 0.01 {
                    *now = [noise(&mut seed), noise(&mut seed), noise(&mut seed)];
                }
                let mut event = event(id as u32, rounded(*now));
                event.size = [(noise(&mut seed) * 4.0).floor() / 4.0; 3];
                event.gain_db = if noise(&mut seed) < 0.02 { i8::MIN } else { -1 };
                events.push(event);
            }
            payloads.push(Payload { at, ramp, events });
            at += 1 + (noise(&mut seed) * 3000.0) as u64;
        }
        for frame in [BLOCK, 1024, 40] {
            let length = 299 * BLOCK / frame * frame;
            let stated = packets(&payloads, length, frame);
            let drawn = curved(packets(&payloads, length, frame));
            for id in 0..3 {
                let most = furthest(&stated, &drawn, id);
                assert!(most <= REACH, "{most} steps off in frames of {frame}");
            }
        }
    }
}

/// The most an object moves from one look to the next.
fn fastest(heard: &[(Place, i8)]) -> f64 {
    let moves = heard
        .windows(2)
        .map(|two| (two[1].0[0] - two[0].0[0]).abs());
    moves.fold(0.0, f64::max)
}

/// A break known of too late to be back on the stream's path by then does not
/// make the objects jump to it.
#[test]
fn a_late_break_gives_the_objects_back_smoothly() {
    let payloads = encoded(200, &[&walk]);
    let mut furthest: f64 = 0.0;
    for at in 60..100usize {
        let mut stream = packets(&payloads, 200 * BLOCK, BLOCK);
        for packet in stream.iter_mut().skip(at) {
            for frame in packet.result.frames.iter_mut() {
                frame.channel_labels.push(RChannelLabel::L);
            }
        }
        let stated = heard(&stream, 0);
        let mut curves = ObjectCurves::default();
        for noted in 0..stream.len() {
            // Half a second ahead, but for what comes from the break on.
            let ahead = |index: usize| index < at;
            if noted == 0 {
                (0..16).for_each(|index| curves.note(&stream[index]));
            } else if ahead(noted + 15) {
                curves.note(&stream[noted + 15]);
            } else if noted >= at {
                curves.note(&stream[noted]);
            }
            release(&mut curves, &mut stream[noted]);
        }
        let drawn = heard(&stream, 0);
        let (limit, moved) = (fastest(&stated), fastest(&drawn));
        assert!(
            moved <= 1.5 * limit,
            "broken off at {at}: {moved} for {limit}"
        );
        let cut = (at as u64 * BLOCK / LOOK) as usize;
        furthest = furthest.max((stated[cut].0[0] - drawn[cut].0[0]).abs() / GRID[0]);
    }
    assert!(
        furthest > 0.2,
        "{furthest}: never far off the stream's path"
    );
}

/// Stopped anywhere, the objects go back to where the stream has them, a
/// quarter of a second away at most, no faster than the stream moves them; and
/// nothing is drawn any more.
#[test]
fn a_stop_gives_the_objects_back_to_the_stream() {
    let still = |_: f64| [0.5, 0.5, 0.0];
    let payloads = encoded(200, &[&walk, &still]);
    let stated = heard(&packets(&payloads, 200 * BLOCK, BLOCK), 0);
    let mut furthest: f64 = 0.0;
    for at in 60..100usize {
        let mut curves = ObjectCurves::default();
        let mut stream = packets(&payloads, 200 * BLOCK, BLOCK);
        for (index, packet) in stream.iter().enumerate() {
            if index < at + 20 {
                curves.note(packet);
            }
        }
        for (index, packet) in stream.iter_mut().enumerate().take(at + 20) {
            match index.cmp(&at) {
                std::cmp::Ordering::Less => release(&mut curves, packet),
                std::cmp::Ordering::Equal => assert!(curves.stop(packet, &DECLARED)),
                std::cmp::Ordering::Greater => {}
            }
        }
        let drawn = heard(&stream, 0);
        let stop = (at as u64 * BLOCK / LOOK) as usize;
        let back = ((at as u64 + 1) * BLOCK + 12_000) / LOOK + 1;
        for (a, b) in stated.iter().zip(&drawn).skip(back as usize) {
            assert!((a.0[0] - b.0[0]).abs() < 1e-9, "stopped at {at}");
        }
        let (limit, moved) = (fastest(&stated), fastest(&drawn[stop - 1..]));
        assert!(moved <= 1.5 * limit, "stopped at {at}: {moved} for {limit}");
        furthest = furthest.max((stated[stop].0[0] - drawn[stop].0[0]).abs() / GRID[0]);
    }
    assert!(furthest > 0.3, "it was never far off the stream's path");
}

/// How the drawing ends in [`a_drawing_that_ends_stays_by_the_path`].
#[derive(Clone, Copy, Debug)]
enum End {
    /// The host stops it.
    Stop,
    /// A frame has too much in it to be redrawn.
    Crowded,
    /// The stream breaks off, which was not known of ahead.
    Break,
    /// It gives channels to others.
    HandOver,
}

/// Wherever the drawing ends, in the middle of a ramp too, and whatever else
/// the object does then, it goes back to its path without ever being further
/// off than half a step, on any axis, at any sample; and without a jump. More
/// streams, or one, with `CURVES_CONTRACT_SEEDS=<first>..<last>`.
#[test]
fn a_drawing_that_ends_stays_by_the_path() {
    const BLOCKS: u64 = 64;
    let asked = std::env::var("CURVES_CONTRACT_SEEDS").ok();
    let asked = asked.and_then(|asked| {
        let (first, last) = asked.split_once("..")?;
        Some((first.parse::<u64>().ok()?..last.parse().ok()?).collect::<Vec<_>>())
    });
    let mut wrong = Vec::new();
    let mut off_in_a_leap = 0;
    let mut given_back = 0;
    for case in asked.unwrap_or_else(|| (0..160).chain([16_246, 16_705]).collect()) {
        let mut seed = (case + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (0..4).for_each(|_| _ = noise(&mut seed));
        let mut below = |most: u64| (noise(&mut seed) * most as f64) as u64;
        let end = [End::Stop, End::Crowded, End::Break, End::HandOver][(case % 4) as usize];
        let frame = [40, 256, 480, 1536][below(4) as usize];
        // It walks on one axis, and now and then goes some steps at once on
        // another, in a ramp or in a few.
        let speed = 0.05 + below(20) as f64 / 100.0;
        let (walks, leaps) = [(0, 1), (0, 2), (1, 0), (1, 2)][below(4) as usize];
        let mut side = 0.0;
        let mut to_go = 0;
        let sides: Vec<f64> = (0..=BLOCKS)
            .map(|_| {
                if to_go == 0 && below(3) == 0 {
                    to_go = 1 + below(3);
                }
                if to_go > 0 {
                    to_go -= 1;
                    let by = (1 + below(6)) as f64;
                    side += if side > 5.0 { -by } else { by };
                }
                side * GRID[leaps]
            })
            .collect();
        let path = |t: f64| {
            let mut place = [0.0; 3];
            place[walks] = t * speed - 0.3;
            place[leaps] = sides[((t * f64::from(RATE)) as u64 / BLOCK).min(BLOCKS) as usize];
            place
        };
        let still = |_: f64| [0.5, 0.5, 0.0];
        let mut payloads = encoded(BLOCKS, &[&path, &still]);
        // It is sent elsewhere before it is there, in some.
        if below(2) == 0 {
            for index in (1..payloads.len()).rev() {
                let mut later = payloads[index].clone();
                let was = payloads[index - 1].events[0].pos[leaps];
                if below(2) == 0 && later.events[0].pos[leaps] != was {
                    payloads[index].events[0].pos[leaps] = was;
                    later.at += 1 + below(BLOCK - 1);
                    payloads.insert(index + 1, later);
                }
            }
        }
        let at = ((BLOCKS / 2 + below(BLOCKS / 3)) * BLOCK + below(BLOCK)) / frame;
        // The host has taken all there was a little before, in some.
        let drained = match below(3) {
            0 => at - below(6000) / frame,
            _ => u64::MAX,
        };
        let stream = || {
            let mut stream = packets(&payloads, BLOCKS * BLOCK / frame * frame, frame);
            let there = &mut stream[at as usize..];
            let told = |events: Vec<REvent>| RMetadataFrame {
                events: events.into(),
                object_channels: RVec::new(),
                channel_gains: RVec::new(),
                name_updates: RVec::new(),
                sample_pos: at * frame + 5_000,
                ramp_duration: 0,
            };
            let first = &mut there[0].result.frames[0].metadata;
            match end {
                End::Stop => {}
                End::Crowded => {
                    for _ in 0..MADE {
                        let mut again = event(1, rounded([0.5, 0.5, 0.0]));
                        again.sample_pos = at * frame + 5_000;
                        first.insert(0, told(vec![again]));
                    }
                }
                End::Break => {
                    for packet in there {
                        packet.result.frames[0]
                            .channel_labels
                            .push(RChannelLabel::L);
                    }
                }
                End::HandOver => {
                    let mut others = told(Vec::new());
                    others.object_channels = DECLARED[..MAX_OBJECTS - 1]
                        .iter()
                        .map(|&(id, channel)| RObjectChannel {
                            id,
                            channel: channel as u32,
                        })
                        .collect();
                    first.insert(0, others);
                }
            }
            stream
        };
        let stated = stream();
        let mut drawn = stream();
        let mut curves = ObjectCurves::new(RATE);
        let mut noted = 0;
        let mut knots = Vec::new();
        let mut again = usize::MAX;
        for index in 0..drawn.len() {
            // Nothing from there on is known of before.
            let known = (index as u64 + AHEAD / frame + 1).min(drawn.len() as u64);
            let known = match end {
                _ if index as u64 >= drained => index as u64 + 1,
                End::Crowded => known,
                _ if (index as u64) < at => known.min(at),
                _ => known,
            };
            while noted < known as usize {
                curves.note(&drawn[noted]);
                noted += 1;
            }
            if matches!(end, End::Stop) && index as u64 == at {
                assert!(curves.stop(&mut drawn[index], &DECLARED));
                break;
            }
            let broken = curves
                .breaks
                .front()
                .is_some_and(|b| b.at <= index as u64 * frame);
            let was_drawn = curves.curves.first().is_some_and(|curve| curve.drawn);
            release(&mut curves, &mut drawn[index]);
            if let Some(curve) = curves.curves.first().filter(|curve| curve.drawn) {
                knots.push((curves.last_knot as usize, curve.from));
            }
            // From the first sample of the frame, not at the next knot: what is
            // stated in between holds.
            let is_drawn = curves.curves.first().is_some_and(|curve| curve.drawn);
            if index as u64 >= at && is_drawn && !was_drawn {
                again = again.min(index * frame as usize);
            }
            if broken && was_drawn && !is_drawn {
                let back = drawn[index].result.frames[0].metadata.first();
                let back = back.map(|meta| meta.events[0].sample_pos - meta.sample_pos);
                assert_eq!(back, Some(0), "{case}");
                given_back += 1;
            }
        }
        let (stated, drawn) = (heard_every(1, &stated, 0), heard_every(1, &drawn, 0));
        // It is where it is taken to be, or next to it: sent where it is going
        // already, it keeps its ramp, which may end a little sooner.
        for &(knot, from) in knots.iter().filter(|knot| knot.0 < drawn.len()) {
            let there = drawn[knot].0;
            let same = (0..3).all(|axis| (from[axis] - there[axis]).abs() < 0.02 * GRID[axis]);
            assert!(same, "{case} at {knot}: {from:?} for {there:?}");
        }
        // A corner may be passed over by a millisecond while it is drawn.
        const MISSED: usize = (LEAST_KNOT * RATE as f64) as usize;
        let steps = |place: &Place, axis: usize| place[axis] / GRID[axis];
        // From one payload to another next to it, it is not run ahead to where
        // the second takes over.
        for two in knots.windows(2).filter(|two| two[1].0 < drawn.len()) {
            let [from, to] = [two[0].0, two[1].0];
            let gap = to.saturating_sub(from);
            if (1..=MISSED).contains(&gap) {
                for axis in 0..3 {
                    let off = |at: usize| steps(&drawn[at].0, axis) - steps(&stated[at].0, axis);
                    let by = (off(to) - off(from)).abs();
                    assert!(by < 0.25, "{case} at {from}: {by} in {gap}");
                }
            }
        }
        let mut most = (0.0, 0, 0);
        for index in MISSED..stated.len() - MISSED {
            for axis in 0..3 {
                let at = steps(&stated[index].0, axis);
                let near = [index - MISSED, index + MISSED].map(|i| steps(&stated[i].0, axis));
                let slack = near
                    .iter()
                    .map(|near| (near - at).abs())
                    .fold(0.0, f64::max);
                let mut off = (steps(&drawn[index].0, axis) - at).abs() - slack;
                // At the end of what is known, it is taken to be about to
                // arrive, and may be sent elsewhere instead.
                if off > REACH && drained != u64::MAX {
                    let since = &stated[index.saturating_sub(2 * BLOCK as usize)..=index];
                    let moves = since
                        .windows(2)
                        .map(|two| (steps(&two[1].0, axis) - steps(&two[0].0, axis)).abs());
                    off += slack - MISSED as f64 * moves.fold(0.0, f64::max);
                }
                if off > most.0 {
                    most = (off, index, axis);
                }
            }
        }
        if most.0 > REACH + 1e-9 {
            wrong.push(format!("{case} {end:?} at {}: {most:?}", at * frame));
        }
        // No faster than the stream moves it, or a step in a ramp, until it is
        // drawn again.
        let there = (at * frame) as usize;
        let fastest = |heard: &[(Place, i8)]| {
            let moves = heard.windows(2).flat_map(|two| {
                (0..3).map(|axis| (steps(&two[1].0, axis) - steps(&two[0].0, axis)).abs())
            });
            moves.fold(0.0, f64::max)
        };
        let after = there + 1..(there + 14_000).min(stated.len()).min(again.max(there + 1));
        let (own, moved) = (fastest(&stated[after.clone()]), fastest(&drawn[after]));
        if moved > own + 1.0 / BLOCK as f64 {
            wrong.push(format!(
                "{case} {end:?} at {there}: moved by {moved} for {own}"
            ));
        }
        let off = (steps(&drawn[there].0, walks) - steps(&stated[there].0, walks)).abs();
        let leap = (steps(&stated[there + 1].0, leaps) - steps(&stated[there].0, leaps)).abs();
        off_in_a_leap += u32::from(off > 0.1 && leap > 1.0 / BLOCK as f64);
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    assert!(
        off_in_a_leap > 10 && given_back > 5,
        "{off_in_a_leap}, {given_back}"
    );
}

/// An object still on its way when the stream breaks off keeps the ramp it has
/// when it is sent there again, however short the one stated then: nothing is
/// drawn as if it had arrived.
#[test]
fn a_ramp_that_outlasts_a_break_is_not_drawn_on() {
    let to = rounded([0.5, 0.0, 0.0]);
    let there = |x: f64| event(0, [to[0] + x * GRID[0], 0.0, 0.0]);
    let other = |x: f64| event(1, [x * GRID[0], 0.0, 0.0]);
    let broken = 30 * BLOCK;
    for (ramp, since) in [(96_000, 10 * BLOCK), (24_000, 2 * BLOCK)] {
        let payload = |at: u64, ramp: u32, events: Vec<REvent>| Payload { at, ramp, events };
        let block = BLOCK as u32;
        let mut payloads = vec![
            payload(0, block, vec![event(0, [0.0; 3]), other(0.0)]),
            payload(broken - since, ramp, vec![there(0.0), other(0.0)]),
            payload(broken, 128, vec![there(0.0), other(0.0)]),
        ];
        for step in 1..20 {
            // Once a way back would be over.
            let at = broken + (4 * step + 5) * BLOCK;
            payloads.push(payload(at, block, vec![there(step as f64)]));
            payloads.push(payload(at + 40, block, vec![other((step % 2) as f64)]));
        }
        let stream = || {
            let mut stream = packets(&payloads, 120 * BLOCK, BLOCK);
            for packet in &mut stream[30..] {
                let labels = &mut packet.result.frames[0].channel_labels;
                labels.push(RChannelLabel::L);
            }
            stream
        };
        let (stated, drawn) = (
            heard_every(1, &stream(), 0),
            heard_every(1, &curved(stream()), 0),
        );
        let off = stated.iter().zip(&drawn);
        let off = off.map(|(a, b)| (a.0[0] - b.0[0]).abs() / GRID[0]);
        let most = off.fold(0.0, f64::max);
        assert!(most > 0.1, "it is drawn later on");
        // (And what a corner passed over by a millisecond makes.)
        assert!(most < REACH + 0.05, "{most} with a ramp of {ramp}");
    }
}

/// So does one sent off by a payload that cannot be followed: its objects are
/// not all sent for the same time, or on the same date.
#[test]
fn a_ramp_that_is_not_followed_is_not_drawn_on() {
    let to = rounded([0.5, 0.0, 0.0]);
    let there = |x: f64| event(0, [to[0] + x * GRID[0], 0.0, 0.0]);
    let other = |x: f64| event(1, [x * GRID[0], 0.0, 0.0]);
    let payload = |at: u64, events: Vec<REvent>| Payload {
        at,
        ramp: BLOCK as u32,
        events,
    };
    for (apart, first) in [(false, false), (true, false), (false, true)] {
        let mut payloads = vec![
            payload(0, vec![event(0, [0.0; 3]), other(0.0)]),
            payload(20 * BLOCK, vec![there(0.0), other(0.0)]),
            payload(22 * BLOCK, vec![there(0.0), other(0.0)]),
        ];
        // Once a way back would be over.
        for step in 1..20 {
            let at = (28 + 4 * step) * BLOCK;
            payloads.push(payload(at, vec![there(step as f64)]));
            payloads.push(payload(at + 40, vec![other((step % 2) as f64)]));
        }
        let stream = || {
            let mut stream = packets(&payloads, 120 * BLOCK, BLOCK);
            let sent = &mut stream[20].result.frames[0].metadata[0].events;
            sent[0].ramp_duration = 96_000;
            if apart {
                sent[1].ramp_duration = 96_000;
                sent[1].sample_pos += 100;
            }
            if first {
                // Nor can the one before it.
                let sent = &mut stream[0].result.frames[0].metadata[0].events;
                sent[0].ramp_duration = 1;
            }
            stream
        };
        let (stated, drawn) = (
            heard_every(1, &stream(), 0),
            heard_every(1, &curved(stream()), 0),
        );
        let off = stated.iter().zip(&drawn);
        let off = off.map(|(a, b)| (a.0[0] - b.0[0]).abs() / GRID[0]);
        let most = off.fold(0.0, f64::max);
        // (And what a corner passed over by a millisecond makes.)
        assert!(
            (0.1..REACH + 0.05).contains(&most),
            "{most}, {apart}, {first}"
        );
    }
}

/// So does one sent there again with a size that is another only past what the
/// renderer keeps of it.
#[test]
fn a_ramp_kept_for_a_size_that_is_the_same_is_not_drawn_on() {
    let to = rounded([0.5, 0.0, 0.0]);
    let there = |x: f64, size: f64| {
        let mut event = event(0, [to[0] + x * GRID[0], 0.0, 0.0]);
        event.size = [size; 3];
        event
    };
    let other = |x: f64| event(1, [x * GRID[0], 0.0, 0.0]);
    let payload = |at: u64, ramp: u32, events: Vec<REvent>| Payload { at, ramp, events };
    let block = BLOCK as u32;
    let almost = 0.25 + 1e-12;
    let mut start = there(0.0, 0.25);
    start.pos = [0.0; 3];
    let mut payloads = vec![
        payload(0, block, vec![start, other(0.0)]),
        payload(20 * BLOCK, 96_000, vec![there(0.0, 0.25), other(0.0)]),
        payload(22 * BLOCK, block, vec![there(0.0, almost), other(0.0)]),
    ];
    for step in 1..20 {
        let at = (22 + 4 * step) * BLOCK;
        payloads.push(payload(at, block, vec![there(step as f64, almost)]));
        payloads.push(payload(at + 40, block, vec![other((step % 2) as f64)]));
    }
    let stream = || packets(&payloads, 120 * BLOCK, BLOCK);
    // (Taken in as the renderer does.)
    let renderer = |mut stream: Vec<DecodedPacket>| {
        for packet in &mut stream {
            let metadata = packet.result.frames[0].metadata.iter_mut();
            for event in metadata.flat_map(|meta| meta.events.iter_mut()) {
                event.size = event.size.map(|size| f64::from(size as f32));
            }
        }
        heard_every(1, &stream, 0)
    };
    let (stated, drawn) = (renderer(stream()), renderer(curved(stream())));
    let off = stated.iter().zip(&drawn);
    let off = off.map(|(a, b)| (a.0[0] - b.0[0]).abs() / GRID[0]);
    let most = off.fold(0.0, f64::max);
    // (And what a corner passed over by a millisecond makes.)
    assert!((0.1..REACH + 0.05).contains(&most), "{most}");

    // Being drawn, it goes back over the ramp it has kept.
    let mut curve = Curve::default();
    curve.send(place_of(&there(0.0, 0.25)), 1000, 96_000);
    curve.send(place_of(&there(0.0, almost)), 2000, block);
    assert_eq!(curve.end, 97_000);
    curve.send(place_of(&there(0.0, 0.5)), 3000, block);
    assert_eq!(curve.end, 3000 + BLOCK);
}

/// Where a segment starts, or the bridge resets itself, the objects are no
/// longer declared, and what is stated of them before they are again is of no
/// effect: the same declaration as before is a new one.
#[test]
fn the_same_declaration_in_a_new_segment_is_a_new_one() {
    let declaration = |stream: &mut Vec<DecodedPacket>, at: usize| {
        let declared = DECLARED.iter().map(|&(id, channel)| RObjectChannel {
            id,
            channel: channel as u32,
        });
        let first = &mut stream[at].result.frames[0].metadata[0];
        first.object_channels = declared.collect();
    };
    for reset in [false, true] {
        for late in [false, true] {
            let mut payloads = encoded(120, &[&walk]);
            // Something stated in the packets of the declarations.
            for at in [40, 64] {
                let index = payloads.partition_point(|payload| payload.at < at * BLOCK);
                if payloads[index].at != at * BLOCK {
                    let mut again = payloads[index - 1].clone();
                    again.at = at * BLOCK;
                    payloads.insert(index, again);
                }
            }
            let mut stream = packets(&payloads, 120 * BLOCK, BLOCK);
            declaration(&mut stream, 0);
            declaration(&mut stream, if late { 64 } else { 40 });
            stream[40].result.did_reset = reset;
            stream[40].result.frames[0].is_new_segment = !reset;
            let mut curves = ObjectCurves::default();
            stream.iter().for_each(|packet| curves.note(packet));
            let points = curves.paths.tracks[0].points.iter();
            let points = points.zip(&curves.paths.corners);
            // Until it is sent on from where it is stated first, and is there.
            let from = if late { 64 } else { 40 } * BLOCK;
            let mut barred = points.filter(|&(point, &at)| at >= from && point.barred);
            let first = barred.next().map(|(_, &at)| at);
            assert_eq!(first, Some(from), "{reset}, {late}");
            let last = barred.next_back().map_or(from, |(_, &at)| at);
            assert_eq!(last > from, late, "{reset}, {late}: until {last}");
        }
    }
}

/// So does one on its way when the option is turned on.
#[test]
fn a_ramp_under_way_when_it_joins_is_not_drawn_on() {
    let to = rounded([0.5, 0.0, 0.0]);
    let block = BLOCK as u32;
    let other = |x: u64| event(1, [x as f64 * GRID[0], 0.0, 0.0]);
    let payload = |at: u64, ramp: u32, events: Vec<REvent>| Payload { at, ramp, events };
    let mut payloads = vec![
        payload(0, block, vec![event(0, [0.0; 3]), other(0)]),
        payload(18 * BLOCK, 240_000, vec![event(0, to), other(0)]),
        payload(75 * BLOCK, block, vec![event(0, to), other(0)]),
    ];
    for step in 1..16 {
        let at = (73 + 4 * step) * BLOCK;
        let there = event(0, [to[0] + step as f64 * GRID[0], 0.0, 0.0]);
        payloads.push(payload(at, block, vec![there]));
        payloads.push(payload(at + 40, block, vec![other(step % 2)]));
    }
    let stream = || {
        let mut stream = packets(&payloads, 150 * BLOCK, BLOCK);
        // Nothing else tells that it is not the start.
        for packet in &mut stream {
            packet.result.frames[0].channel_labels.clear();
        }
        stream
    };
    let mut drawn = stream();
    let after = drawn.split_off(20);
    drawn.extend(curved_by(
        &mut ObjectCurves::joining(RATE, &DECLARED),
        after,
    ));
    let (stated, drawn) = (heard_every(1, &stream(), 0), heard_every(1, &drawn, 0));
    let off = stated.iter().zip(&drawn);
    let off = off.map(|(a, b)| (a.0[0] - b.0[0]).abs() / GRID[0]);
    let most = off.fold(0.0, f64::max);
    // (And what a corner passed over by a millisecond makes.)
    assert!((0.1..REACH + 0.05).contains(&most), "{most}");
}

/// So does one on its way back to the stream's path, after a break not known of
/// in time: nothing is drawn as if it were there, to be made up for at once.
#[test]
fn a_way_back_is_not_drawn_on() {
    let block = BLOCK as u32;
    let mut late = 0.0f64;
    for at in 60..100usize {
        let broken = at as u64 * BLOCK;
        let mut payloads = encoded(200, &[&walk]);
        // It is stated again there, and the other one next to every payload.
        let index = payloads.partition_point(|payload| payload.at < broken);
        if payloads
            .get(index)
            .is_none_or(|payload| payload.at != broken)
        {
            let mut again = payloads[index - 1].clone();
            again.at = broken;
            payloads.insert(index, again);
        }
        for index in (0..payloads.len()).rev() {
            let at = payloads[index].at;
            let events = vec![event(1, [(at / BLOCK % 2) as f64 * GRID[0], 0.0, 0.0])];
            let next = Payload {
                at: at + 40,
                ramp: block,
                events,
            };
            payloads.insert(index + 1, next);
        }
        let mut stream = packets(&payloads, 200 * BLOCK, BLOCK);
        for packet in &mut stream[at..] {
            let labels = &mut packet.result.frames[0].channel_labels;
            labels.push(RChannelLabel::L);
        }
        let mut curves = ObjectCurves::new(RATE);
        let mut noted = 0;
        for index in 0..stream.len() {
            let known = (index + 17).min(if index < at { at } else { stream.len() });
            while noted < known {
                curves.note(&stream[noted]);
                noted += 1;
            }
            release(&mut curves, &mut stream[index]);
        }
        let drawn = heard_every(1, &stream, 0);
        let after = &drawn[at * BLOCK as usize..][..14_000];
        let moved = after
            .windows(2)
            .map(|two| (two[1].0[0] - two[0].0[0]).abs());
        late = late.max(moved.fold(0.0, f64::max) / GRID[0]);
    }
    // The stream makes a step in a block.
    assert!(late < 1.5 / BLOCK as f64, "{late}");
}

/// What takes an object back to the stream is as slow as it may be, and no
/// slower than keeps it by its path.
#[test]
fn a_way_back_has_its_pace() {
    let off_by = |off: f64, left: f64, own: u64| {
        let place = |steps: f64| [steps * GRID[0], 0.0, 0.0, 0.0, 0.0, 0.0];
        let curve = Curve {
            off: [off, 0.0, 0.0],
            next: place(off),
            to: place(left),
            end: 1000 + own,
            ..Curve::default()
        };
        curve.let_go(1000, 1.0, RATE).1
    };
    let quarter = RATE / 4;
    // Where it stands, two steps a second.
    assert_eq!(off_by(0.5, 0.0, 0), quarter);
    assert_eq!(off_by(-0.25, 0.0, 0), quarter / 2);
    assert_eq!(off_by(0.5, 0.0, 1536), quarter);
    // On its way, the ramp it has, longer for as long as it is no further off.
    assert_eq!(off_by(-0.5, 4.5, 900), 1000);
    assert_eq!(off_by(0.5, 5.5, 900), 1000);
    assert_eq!(off_by(0.5, 5.5, 60_000), 60_000);
}
