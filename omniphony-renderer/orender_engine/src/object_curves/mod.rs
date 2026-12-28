//! Takes the steps of the payload's grid out of the objects' movements, from
//! what is known of them half a second ahead.
//!
//! A delivery payload rounds a position to a coarse grid, one part in 62
//! across the room and one in 15 up it, and states an update when the code
//! changes. A slow movement is then a staircase: the object stands still,
//! crosses a step in some 30 ms, and stands still again. This finds the
//! movements that were rounded and redraws them, each axis on its own as it
//! was rounded, as the path of least acceleration that stays within half a
//! step of the path stated.
//!
//! The method is harlettizer's `--curves` (`hz_programme::curve`,
//! GPL-3.0-or-later, as this is), which redraws a file it has whole. Here the
//! path is drawn while it is played: at each knot, some 30 ms apart, the rest
//! of what is known is redrawn from where the object is, and its first stretch
//! is what the object plays.
//!
//! [`ObjectCurves::note`] sees each packet as it is decoded, and
//! [`ObjectCurves::release`] the same packets, in the same order, once enough
//! of what follows has been noted ([`crate::look_ahead`]); it rewrites the
//! packet's metadata in place. What it leaves alone, update for update:
//!
//! - positions that are not on the grid: nobody rounded them;
//! - an object that does not move, or trembles between two codes, or jumps, or
//!   goes from stop to stop;
//! - every gain, and every size but for what it changes by in a millisecond;
//! - what is on the other side of a jump, a silence, a segment or a reset.

mod movement;
mod path;
mod solver;

use crate::decode_step::DecodedPacket;
use abi_stable::std_types::RVec;
use bridge_api::{
    RChannelGain, RChannelLabel, RDecodedFrame, REvent, RMetadataFrame, RObjectChannel,
};
use movement::{Finder, LONGEST_HOLD, Seen};
use path::{GRID, Paths, Place, Track};
use solver::Solver;
use std::collections::VecDeque;

/// How far from the path stated the one drawn may go, in steps, at a knot.
/// Between two knots both are straight lines, but for a corner of the stated
/// one less than [`LEAST_KNOT`] past a knot.
const REACH: f64 = 0.5;

/// From one knot to the next, in seconds: at most, and at least but where a
/// movement ends.
const KNOT: f64 = 0.032;
const LEAST_KNOT: f64 = 0.001;

/// Updates of one object the renderer holds for later at once: with one more,
/// it plays the first at once (`SCHEDULE_CAPACITY` in its `schedule`).
const HELD: usize = 8;

/// Updates made or completed in a frame, at most, and so lists kept to make
/// them from: those for later, and as many that are due at once.
const MADE: usize = 2 * HELD;

/// How fast an object whose movement turns out to be over, or none, or that is
/// no longer to be drawn, goes back to the path stated, in steps a second.
const RETURN: f64 = 2.0;

/// Knots looked at ahead, at most.
const MAX_KNOTS: usize = 64;

/// Objects followed, at most: what a presentation can hold.
const MAX_OBJECTS: usize = 128;

/// What is drawn of one object.
#[derive(Clone, Copy, Debug, Default)]
struct Curve {
    /// How far it is from the path stated on each axis, in steps: at the last
    /// knot, and at the one before.
    off: [f64; 3],
    before: [f64; 3],
    /// It is being taken along the path drawn.
    drawn: bool,
    /// What the update of this knot says, when there is one for it.
    update: Option<(Place, u32)>,
    /// Where the stream last sent it, and when it was to be there.
    to: Place,
    end: u64,
}

impl Curve {
    /// The update that gives the object back to the stream at `now`: the rest
    /// of the ramp the stream has it on, or `least` samples if that is more.
    fn let_go(&self, now: u64, least: u64) -> (Place, u32) {
        let ramp = self.end.saturating_sub(now).max(least);
        (self.to, u32::try_from(ramp).unwrap_or(u32::MAX))
    }

    /// The stream sends it to `to` at `at`.
    fn send(&mut self, to: Place, at: u64, ramp: u32) {
        // Sent there already, it keeps its ramp.
        if self.to != to || self.end == 0 {
            self.to = to;
            self.end = at + u64::from(ramp);
        }
    }

    /// How far it is from the path stated, `part` of the way from the last
    /// knot to the next.
    fn off_at(&self, part: f64) -> [f64; 3] {
        std::array::from_fn(|axis| self.before[axis] + (self.off[axis] - self.before[axis]) * part)
    }
}

/// What the stream last stated of an object: never what is drawn of it.
struct Stated {
    event: REvent,
    /// When it did, its gain and its place: one may be stated without the
    /// other, and not in the order of their dates.
    gain_at: u64,
    place_at: u64,
}

/// Where the stream breaks off.
#[derive(Clone, Copy, Debug)]
struct Break {
    at: u64,
    /// The renderer starts anew there, with a segment, a reset or a rate:
    /// nothing of what it was told before holds, or may be told after.
    anew: bool,
}

/// See the [module docs](self).
#[derive(Default)]
pub struct ObjectCurves {
    paths: Paths,
    /// One for each of [`Paths::tracks`].
    curves: Vec<Curve>,
    /// Those noted and not released, in order.
    breaks: VecDeque<Break>,
    /// Samples noted and released: the clock everything here is dated on.
    noted: u64,
    released: u64,
    /// The latest date noted.
    latest: u64,
    /// The next knot, and the last one; none until an object is stated.
    knot: Option<u64>,
    last_knot: u64,
    /// The last knot an object was being drawn at.
    drawn: Option<u64>,
    /// The rate of the frame being released.
    rate: u32,
    /// What a noted frame is compared to the one before for.
    noted_rate: u32,
    labels: Vec<RChannelLabel>,
    channels: Vec<RObjectChannel>,
    /// What the stream last stated of each object, in its order, and of the
    /// fixed channels: an update between two payloads states them all again,
    /// as a payload does. Every payload is taken in by [`Self::state`], drawn
    /// over or left as it is, and nothing else changes these: what an update
    /// added says of an object that is not drawn is what the stream does.
    stated: Vec<Stated>,
    gains: RVec<RChannelGain>,
    /// A packet has gone by as it is since the last frame released: what it
    /// states is only known in part.
    passed_by: bool,
    /// The dates of the updates released already and not due yet, the latest
    /// ones: see [`Self::hold`].
    held: Vec<u64>,
    /// The start of the frame each update noted and not released yet comes
    /// with, and its date.
    to_come: VecDeque<(u64, u64)>,
    /// The dates of the updates that redrawing a frame would add.
    added: Vec<u64>,
    /// The bridge's clock less this one.
    bridge_clock: u64,
    finder: Finder,
    solver: Solver,
    times: Vec<u64>,
    paced: Vec<f64>,
    /// The memory of frames already rendered, to make the updates from. Each
    /// kind on its own: a payload with room for every object may have none for
    /// the gains.
    spare_events: Spare<REvent>,
    spare_gains: Spare<RChannelGain>,
    spare_lists: Spare<RMetadataFrame>,
    bounds: Vec<[f64; 2]>,
    path: Vec<f64>,
}

/// The sample `event`, of a payload at `sample_pos`, takes effect on, on the
/// clock `start`, the first sample of its frame, is on. As the engine dates it:
/// one before its frame, or a second or more after it, is due at once.
fn due(event: &REvent, sample_pos: u64, start: u64, rate: u32) -> u64 {
    let offset = event.sample_pos.saturating_sub(sample_pos);
    if offset >= u64::from(rate.max(1)) {
        start
    } else {
        start + offset
    }
}

/// The date of each update in `frame`, which starts at `start`: of one that
/// states an object several times, the last date, that many times.
fn dates(frame: &RDecodedFrame, start: u64, rate: u32) -> impl Iterator<Item = u64> {
    frame.metadata.iter().flat_map(move |meta| {
        let dates = meta
            .events
            .iter()
            .map(|event| due(event, meta.sample_pos, start, rate));
        std::iter::repeat_n(
            dates.max().unwrap_or(start),
            most_stated(&meta.events).min(HELD + 1),
        )
    })
}

/// How many updates in `frame` state objects.
fn stating(frame: &RDecodedFrame) -> usize {
    let updates = frame.metadata.iter();
    updates.filter(|meta| !meta.events.is_empty()).count()
}

/// How many times the object stated the most is.
fn most_stated(events: &[REvent]) -> usize {
    // Each one once, in order, as decoders give them.
    if events.is_sorted_by(|a, b| a.id < b.id) {
        return events.len().min(1);
    }
    // (Too many to follow, they are too many to compare.)
    if events.len() > MAX_OBJECTS {
        return events.len();
    }
    let times = |id| events.iter().filter(|event| event.id == id).count();
    events
        .iter()
        .map(|event| times(event.id))
        .max()
        .unwrap_or(0)
}

/// How many samples an object that is `off` the path stated, in steps, takes
/// to go back to it.
fn way_back(off: [f64; 3], rate: u32) -> u64 {
    let furthest = off
        .into_iter()
        .fold(0.0, |most: f64, off| most.max(off.abs()));
    (furthest / RETURN * f64::from(rate)).ceil() as u64
}

/// The room on each axis. An object below the listener has gone through the
/// floor, and only such a one may.
fn walls(track: &Track) -> [[f64; 2]; 3] {
    let floor = if track.below { -1.0 } else { 0.0 };
    [[-1.0, 1.0], [-1.0, 1.0], [floor, 1.0]]
}

impl ObjectCurves {
    /// Forget everything: the next packet noted and released starts a stream.
    pub fn clear(&mut self) {
        self.paths.clear();
        self.curves.clear();
        self.breaks.clear();
        self.noted = 0;
        self.latest = 0;
        self.released = 0;
        self.knot = None;
        self.last_knot = 0;
        self.drawn = None;
        self.labels.clear();
        self.channels.clear();
        self.stated.clear();
        self.gains.clear();
        self.passed_by = false;
        self.held.clear();
        self.to_come.clear();
    }

    /// Whether an object is being drawn, or was in the last two seconds: a
    /// scene's movements come and go.
    pub fn at_work(&self) -> bool {
        self.drawn
            .is_some_and(|at| self.released < at + 2 * u64::from(self.rate))
    }

    /// Take in what a packet that has just been decoded states.
    pub fn note(&mut self, packet: &DecodedPacket) {
        // Its frames are not rendered.
        if !packet.result.error_message.is_empty() {
            return;
        }
        if packet.result.did_reset {
            self.break_off(self.noted, true);
        }
        for frame in packet.result.frames.iter() {
            self.note_frame(frame);
        }
    }

    fn note_frame(&mut self, frame: &RDecodedFrame) {
        let start = self.noted;
        self.noted += u64::from(frame.sample_count);
        let anew = frame.is_new_segment || frame.sampling_frequency != self.noted_rate;
        if anew || frame.channel_labels[..] != self.labels[..] {
            self.break_off(start, anew);
            self.noted_rate = frame.sampling_frequency;
            self.labels.clear();
            self.labels.extend_from_slice(&frame.channel_labels);
        }
        let dates = dates(frame, start, self.noted_rate);
        self.to_come.extend(dates.map(|at| (start, at)));
        for meta in frame.metadata.iter() {
            let declared = &meta.object_channels[..];
            let same =
                |a: &RObjectChannel, b: &RObjectChannel| (a.id, a.channel) == (b.id, b.channel);
            if !declared.is_empty()
                && !(declared.len() == self.channels.len()
                    && declared.iter().zip(&self.channels).all(|(a, b)| same(a, b)))
            {
                self.break_off(start, false);
                self.channels.clear();
                self.channels.extend(declared.iter().copied());
            }
            let Some(first) = meta.events.first() else {
                continue;
            };
            let rate = self.noted_rate;
            let at = due(first, meta.sample_pos, start, rate);
            let (mut earliest, mut latest) = (at, at);
            let mut together = true;
            for event in meta.events.iter() {
                let at = due(event, meta.sample_pos, start, rate);
                (earliest, latest) = (earliest.min(at), latest.max(at));
                together &= event.ramp_duration == first.ramp_duration;
            }
            // Where dates go back, no update is to be added past the earliest,
            // nor until they are past the latest: it would undo what is due
            // between them.
            let in_order = earliest == latest && earliest >= self.latest;
            self.latest = self.latest.max(latest);
            if !(together && in_order)
                || meta.events.len() > MAX_OBJECTS
                || self.paths.tracks.len() > MAX_OBJECTS
                || !self.paths.state(
                    at,
                    first.ramp_duration,
                    f64::from(first.ramp_duration) < LEAST_KNOT * f64::from(rate),
                    &meta.events,
                )
            {
                self.break_off(earliest, false);
            }
        }
        self.curves
            .resize(self.paths.tracks.len(), Curve::default());
    }

    fn break_off(&mut self, at: u64, anew: bool) {
        if self.paths.break_off(at, anew) || anew {
            let index = self.breaks.partition_point(|b| b.at <= at);
            self.breaks.insert(index, Break { at, anew });
        }
    }

    /// Nothing is drawn from here until the objects are stated again. What the
    /// stream has stated of them still holds.
    fn forget_objects(&mut self) {
        self.paths.forget_unstated();
        self.curves.clear();
        self.curves
            .resize(self.paths.tracks.len(), Curve::default());
        self.knot = None;
    }

    /// Rewrite the metadata of a frame about to be rendered, the oldest one
    /// noted and not released yet. (Not those of a packet that failed: they
    /// are neither noted nor rendered.)
    pub fn release(&mut self, frame: &mut RDecodedFrame) {
        let start = self.released;
        self.released += u64::from(frame.sample_count);
        self.rate = frame.sampling_frequency;
        let anew = |b: &Break| b.anew && b.at <= start;
        if let Some(last) = self.breaks.iter().rposition(anew) {
            self.breaks.drain(..=last);
            self.forget_objects();
            self.stated.clear();
            self.gains.clear();
            self.held.clear();
            self.passed_by = false;
        }
        self.held.retain(|&at| at > start);
        // (Taken out below, once it is known what the frame gets.)
        let own = dates(frame, start, self.rate).count();
        if let Some(meta) = frame.metadata.first() {
            self.bridge_clock = meta.sample_pos.wrapping_sub(start);
        } else if !self.passed_by
            && self.knot.is_none_or(|knot| knot >= self.released)
            && self.breaks.front().is_none_or(|b| b.at >= self.released)
        {
            return;
        }
        if std::mem::take(&mut self.passed_by) || self.crowded(start, frame) {
            self.leave_frame(start, frame);
        } else {
            self.release_frame(start, frame);
        }
        self.to_come.drain(..own.min(self.to_come.len()));
        let end = self.released;
        self.hold(dates(frame, start, self.rate).filter(|&at| at > end));
    }

    /// Updates released for later are due at `dates`. Of those, the latest are
    /// enough to tell when the renderer has room for one more, and a stream
    /// may state more of them without a sample for as long as it likes.
    fn hold(&mut self, dates: impl Iterator<Item = u64>) {
        for at in dates {
            if self.held.len() <= HELD {
                self.held.push(at);
            } else if let Some(first) = self.held.iter_mut().min()
                && *first < at
            {
                *first = at;
            }
        }
    }

    /// Whether the renderer would have more updates of an object to hold than
    /// it can, now or in a frame to come, were `frame` redrawn: with a knot
    /// everywhere [`Self::next_knot`] would put one.
    fn crowded(&mut self, start: u64, frame: &RDecodedFrame) -> bool {
        self.added.clear();
        if self.paths.tracks.is_empty() {
            return false;
        }
        let dates = || dates(frame, start, self.rate);
        let last = dates().fold(self.released.saturating_sub(1), u64::max);
        // What comes with the frames until then is to be known.
        if last > self.noted {
            return true;
        }
        // A break not known of in time gives the objects back beside them.
        let breaks = self.breaks.iter().filter(|b| b.at <= last);
        self.added.extend(breaks.map(|_| last));
        let mut knot = self.knot.into_iter().chain(dates()).min();
        while let Some(now) = knot.filter(|&now| now <= last) {
            if now > start && dates().all(|at| at != now) {
                self.added.push(now);
            }
            if self.added.len() > HELD {
                return true;
            }
            knot = Some(self.next_knot(now));
        }
        // One more may be added on the first sample, where nothing is held.
        let own = stating(frame);
        own + self.added.len() >= MADE || !self.room_for_added(start)
    }

    /// Whether the renderer can hold the updates `added` in the frame that
    /// starts at `start`, in it and in those to come: beside the ones it holds
    /// already, and the stream's own.
    fn room_for_added(&self, start: u64) -> bool {
        let last = self.added.iter().copied().max().unwrap_or(0);
        let later = self.to_come.iter().map(|&(frame, _)| frame);
        let mut frames = std::iter::once(start).chain(later.take_while(|&frame| frame < last));
        frames.all(|frame| {
            let after = |at: &&u64| **at > frame;
            let own = self.to_come.iter().take_while(|&&(with, _)| with <= frame);
            let own = own.filter(|&&(_, at)| at > frame).count();
            let released = self.held.iter().filter(after).count();
            own + released + self.added.iter().filter(after).count() <= HELD
        })
    }

    /// Leave a frame as the stream has it: the objects are given back to it on
    /// the first sample, and followed again from what is decoded next.
    fn leave_frame(&mut self, start: u64, frame: &mut RDecodedFrame) {
        self.give_back(start, &mut frame.metadata);
        for meta in frame.metadata.iter() {
            self.state(meta, start, self.rate, u64::MAX);
        }
        // All that is noted is cut there, and so are the breaks in it.
        self.paths.break_off(start, false);
        self.breaks.retain(|b| b.anew);
        self.forget_objects();
    }

    /// Give every object being drawn back to the stream in the frame that
    /// starts at `start`, on its first sample.
    fn give_back(&mut self, start: u64, metadata: &mut RVec<RMetadataFrame>) {
        // An update released already may be due only later: that is one more to
        // hold. Without room for it, the stream's own take the objects back.
        let now = start.max(self.last_knot);
        let rate = self.rate;
        // Among the payloads by its date, and after what they state before it.
        let after = |meta: &RMetadataFrame| {
            let first = meta.events.first();
            first.is_some_and(|event| due(event, meta.sample_pos, start, rate) >= now)
        };
        let index = metadata.iter().position(after).unwrap_or(metadata.len());
        for meta in &metadata[..index] {
            self.state(meta, start, rate, now);
        }
        for meta in &metadata[index..] {
            self.state_objects(meta, start, rate, now);
        }
        self.added.clear();
        self.added.push(now);
        if self.let_go(now) && (now == start || self.room_for_added(start)) {
            self.insert(metadata, index, now, start, 0);
        }
    }

    /// Stop at a packet that is rendered as it is: give every object back to
    /// the stream on its first sample, and forget everything. False when the
    /// packet has no sample to do it on: the next one is to be given too, or
    /// released if the drawing is to go on after all.
    #[must_use]
    pub fn stop(&mut self, packet: &mut DecodedPacket) -> bool {
        if !packet.result.error_message.is_empty() {
            return false;
        }
        let start = self.released;
        // What starts anew has nothing to be given back.
        let mut anew =
            packet.result.did_reset || self.breaks.iter().any(|b| b.anew && b.at <= start);
        let mut frames = packet.result.frames.iter_mut();
        let first = frames.find(|frame| {
            anew |= frame.is_new_segment;
            let plays = frame.sample_count > 0;
            if !plays {
                self.pass_by(start, frame);
            }
            plays
        });
        match first {
            Some(frame) if !anew => {
                if let Some(meta) = frame.metadata.first() {
                    self.bridge_clock = meta.sample_pos.wrapping_sub(start);
                }
                self.give_back(start, &mut frame.metadata);
            }
            None if !anew => return false,
            _ => {}
        }
        self.clear();
        true
    }

    /// Take in a frame without a sample that is rendered as it is, at `start`,
    /// before the objects are given back.
    fn pass_by(&mut self, start: u64, frame: &RDecodedFrame) {
        let rate = frame.sampling_frequency;
        // What is given back on the first sample comes after it.
        let until = start.max(self.last_knot) + 1;
        for meta in frame.metadata.iter() {
            self.state(meta, start, rate, until);
        }
        // (It may not have been noted: the option was off.)
        self.latest = dates(frame, start, rate).fold(self.latest, u64::max);
        let own = dates(frame, start, rate).count();
        self.to_come.drain(..own.min(self.to_come.len()));
        self.hold(dates(frame, start, rate).filter(|&at| at > start));
        self.passed_by = true;
    }

    /// Take in what a payload of the stream states, in a frame that starts at
    /// `start`: of the objects, what is due before `until`.
    fn state(&mut self, meta: &RMetadataFrame, start: u64, rate: u32, until: u64) {
        self.state_gains(meta);
        self.state_objects(meta, start, rate, until);
    }

    /// The gains of the fixed channels are due as they come, whatever the date
    /// of their payload.
    fn state_gains(&mut self, meta: &RMetadataFrame) {
        if !meta.channel_gains.is_empty() {
            self.gains.clear();
            self.gains.extend(meta.channel_gains.iter().copied());
        }
    }

    fn state_objects(&mut self, meta: &RMetadataFrame, start: u64, rate: u32, until: u64) {
        for event in meta.events.iter() {
            let at = due(event, meta.sample_pos, start, rate);
            if at >= until {
                continue;
            }
            let track = self.track(event.id);
            let mut stated = self.stated.iter_mut();
            let sent = match stated.find(|told| told.event.id == event.id) {
                Some(told) => {
                    if told.gain_at <= at {
                        told.gain_at = at;
                        told.event.gain_db = event.gain_db;
                    }
                    let sent = event.has_pos && told.place_at <= at;
                    if sent {
                        told.place_at = at;
                        place_event(&mut told.event, &place_of(event), event.ramp_duration);
                    }
                    sent
                }
                None => {
                    if self.stated.len() >= MAX_OBJECTS {
                        // In the place of one that is not followed.
                        let of = |told: &Stated| self.track(told.event.id).is_none();
                        let Some(old) = self.stated.iter().position(of) else {
                            continue;
                        };
                        self.stated.swap_remove(old);
                    }
                    self.stated.push(Stated {
                        event: event.clone(),
                        gain_at: at,
                        place_at: if event.has_pos { at } else { 0 },
                    });
                    event.has_pos
                }
            };
            if sent && let Some(track) = track {
                self.curves[track].send(place_of(event), at, event.ramp_duration);
            }
        }
    }

    /// Take the metadata of a frame that has been rendered back, so that the
    /// updates of the next ones need no memory of their own. Frame by frame:
    /// a packet may be seconds long.
    pub fn recycle(&mut self, frame: &mut RDecodedFrame) {
        let mut list = std::mem::take(&mut frame.metadata);
        for meta in list.drain(..) {
            self.spare_events.keep(meta.events);
            self.spare_gains.keep(meta.channel_gains);
        }
        self.spare_lists.keep(list);
    }

    fn release_frame(&mut self, start: u64, frame: &mut RDecodedFrame) {
        let end = self.released;
        let anew = self.breaks.iter().find(|b| b.anew);
        let anew = anew.map_or(u64::MAX, |b| b.at);
        let rate = frame.sampling_frequency;
        let mut index = 0;
        loop {
            let payload = match frame.metadata.get(index) {
                Some(meta) => {
                    let Some(first) = meta.events.first() else {
                        self.state_gains(meta);
                        index += 1;
                        continue;
                    };
                    Some(due(first, meta.sample_pos, start, frame.sampling_frequency))
                }
                None => None,
            };
            // What comes next: the payload, or a knot before it. A knot on the
            // payload's sample is the payload's.
            let knot = self.knot.filter(|&knot| {
                knot < anew
                    && match payload {
                        Some(at) => knot <= at,
                        None => knot < end,
                    }
            });
            let Some(now) = knot.or(payload) else {
                return;
            };
            if now >= anew {
                // The renderer has started anew by then: it is never played,
                // but for its gains.
                self.state_gains(&frame.metadata[index]);
                index += 1;
                continue;
            }
            if self.breaks.front().is_some_and(|b| b.at <= now) {
                // The objects have been given back on the sample before, but
                // when the break was not known of yet.
                self.breaks.pop_front();
                if self.let_go(now) {
                    self.insert(&mut frame.metadata, index, now, start, 0);
                    index += 1;
                }
                self.forget_objects();
                continue;
            }
            let on_payload = payload == Some(now);
            if on_payload && frame.metadata[index].events.len() > MAX_OBJECTS {
                self.state(&frame.metadata[index], start, rate, u64::MAX);
                index += 1;
                continue;
            }
            if on_payload {
                self.state(&frame.metadata[index], start, rate, u64::MAX);
            }
            let ramp = self.draw(now);
            if on_payload {
                self.rewrite(&mut frame.metadata[index]);
            } else if let Some(ramp) = ramp {
                self.insert(&mut frame.metadata, index, now, start, ramp);
            } else {
                continue;
            }
            index += 1;
        }
    }

    fn track(&self, id: u32) -> Option<usize> {
        self.paths.tracks.iter().position(|track| track.id == id)
    }

    /// How much of the way from the last knot to the next is done at `now`.
    fn part(&self, now: u64) -> f64 {
        match self.knot {
            Some(knot) if (self.last_knot..knot).contains(&now) => {
                (now - self.last_knot) as f64 / (knot - self.last_knot) as f64
            }
            _ => 1.0,
        }
    }

    /// Give every object being drawn back to the stream, from where it is and
    /// no faster than one whose movement is over. Returns whether there was
    /// one.
    fn let_go(&mut self, now: u64) -> bool {
        let mut any = false;
        let part = self.part(now);
        for curve in &mut self.curves {
            let back = way_back(curve.off_at(part), self.rate);
            curve.update = curve.drawn.then(|| curve.let_go(now, back));
            curve.drawn = false;
            any |= curve.update.is_some();
        }
        any
    }

    /// Draw every object's path from knot `now` to the next. Returns how long
    /// that is when an object has an update to be told of.
    fn draw(&mut self, now: u64) -> Option<u32> {
        let rate = f64::from(self.rate.max(1));
        let part = self.part(now);
        if part < 1.0 {
            // A payload that was not known of yet at the last knot: the
            // objects are only part of the way to this one.
            for curve in &mut self.curves {
                curve.off = curve.off_at(part);
            }
        }
        self.paths
            .forget_before(now.saturating_sub((2.0 * LONGEST_HOLD * rate) as u64));
        let next = self.next_knot(now);
        let seen = Seen {
            now,
            until: self.noted.max(next),
            rate,
        };
        let mut any = false;
        for index in 0..self.curves.len() {
            self.draw_object(index, next, seen);
            any |= self.curves[index].update.is_some();
        }
        if self.curves.iter().any(|curve| curve.drawn) {
            self.drawn = Some(now);
        }
        self.last_knot = now;
        self.knot = Some(next);
        any.then_some((next - now) as u32)
    }

    /// The knot after `now`: the next corner of the paths stated, or part of
    /// the way there when it is far. Every payload is one, and the sample
    /// before every break, where the objects are given back; the end of a ramp
    /// is not when it is next to `now` or to one of these.
    fn next_knot(&self, now: u64) -> u64 {
        let rate = f64::from(self.rate.max(1));
        let longest = ((KNOT * rate) as u64).max(1);
        let least = (LEAST_KNOT * rate) as u64;
        let Paths {
            starts, corners, ..
        } = &self.paths;
        let start = starts.get(starts.partition_point(|&at| at <= now)).copied();
        let mut breaks = self.breaks.iter().map(|b| b.at.saturating_sub(1));
        let start = start.into_iter().chain(breaks.find(|&at| at > now)).min();
        let corner = corners
            .get(corners.partition_point(|&at| at <= now + least))
            .copied();
        let next = match (start, corner) {
            (Some(start), Some(corner)) if corner + least < start => Some(corner),
            (Some(start), _) => Some(start),
            (None, corner) => corner,
        };
        match next.map(|at| at - now) {
            Some(gap) if gap <= longest + least => now + gap,
            Some(gap) if gap < 2 * longest => now + gap / 2,
            _ => now + longest,
        }
    }

    fn draw_object(&mut self, index: usize, next: u64, seen: Seen) {
        let track = &self.paths.tracks[index];
        let curve = self.curves[index];
        let now = seen.now;
        let mut off = [0.0; 3];
        let mut moving = false;
        let mut barred = false;
        let lately = track.moved_until as f64 + LONGEST_HOLD * seen.rate >= now as f64;
        if lately || curve.off != off {
            // The interval the knot is in, and the first one after it that
            // nothing may be drawn in.
            let here = self
                .paths
                .corners
                .partition_point(|&at| at <= now)
                .saturating_sub(1);
            self.finder.look_at(&self.paths, track, seen);
            let bar = (here..track.points.len()).find(|&i| track.points[i].barred);
            let bar = bar.map(|i| self.paths.corners[i]);
            let leap = self.finder.leaps.iter().find(|leap| leap.1 > now);
            let bar = bar.into_iter().chain(leap.map(|leap| leap.0)).min();
            // A jump is made as stated, to the sample.
            barred = bar.is_some_and(|bar| bar <= now);
            if !barred {
                for (axis, off) in off.iter_mut().enumerate() {
                    let drawn = self
                        .finder
                        .movement(&self.paths, &self.paths.tracks[index], axis, seen)
                        .and_then(|movement| {
                            self.draw_axis(index, axis, next, seen, bar, movement)
                        });
                    moving |= drawn.is_some();
                    *off = drawn.unwrap_or_else(|| {
                        let was = curve.off[axis];
                        let back = RETURN * (next - now) as f64 / seen.rate;
                        was.signum() * (was.abs() - back).max(0.0)
                    });
                }
            }
        }
        let track = &self.paths.tracks[index];
        let there = !barred && (curve.off != [0.0; 3] || off != [0.0; 3]);
        let update = if moving || there {
            // An object still on its way at a payload, less than a millisecond
            // from the end of its ramp, is taken to that end: what was left
            // would last to the next knot.
            let least = (LEAST_KNOT * seen.rate) as u64;
            let corner = self.paths.corners.partition_point(|&at| at < next);
            let end = (corner + 1..track.points.len())
                .take_while(|&i| {
                    !track.points[corner].turn
                        && !track.points[i - 1].barred
                        && self.paths.corners[i] <= next + least
                })
                .find(|&i| track.points[i].turn);
            let mut place = match end {
                Some(end) => track.points[end].place,
                None => self.paths.place(track, next),
            };
            for (axis, [floor, ceiling]) in walls(track).into_iter().enumerate() {
                let stated = place[axis];
                place[axis] =
                    (stated + off[axis] * GRID[axis]).clamp(stated.min(floor), stated.max(ceiling));
            }
            Some((place, (next - now) as u32))
        } else if curve.drawn {
            // Still off the path stated, it is told too late of what bars the
            // way: a jump is made as stated, a break lets it go back.
            let breaks = self.breaks.front().is_some_and(|b| b.at <= now + 1);
            let back = if breaks {
                way_back(curve.off, self.rate)
            } else {
                0
            };
            Some(curve.let_go(now, back))
        } else {
            None
        };
        self.curves[index] = Curve {
            off,
            before: curve.off,
            drawn: moving || there,
            update,
            ..curve
        };
    }

    /// Where the path of least acceleration through what is known of
    /// `movement` is at `next`, as steps off the path stated.
    fn draw_axis(
        &mut self,
        index: usize,
        axis: usize,
        next: u64,
        seen: Seen,
        bar: Option<u64>,
        movement: movement::Movement,
    ) -> Option<f64> {
        let now = seen.now;
        let ahead = bar.map_or(seen.until, |bar| bar.min(seen.until));
        // Known to end, the path is back on the one stated there.
        let stop = match (movement.end, bar) {
            (Some(end), _) => Some(end.min(ahead)),
            (None, Some(bar)) if bar <= seen.until => Some(bar),
            _ => None,
        };
        if stop.is_some_and(|stop| stop <= next) {
            return Some(0.0);
        }
        let limit = stop.unwrap_or(ahead);
        let least = (LEAST_KNOT * seen.rate) as u64;
        let before = if self.last_knot < now {
            self.last_knot
        } else {
            now.saturating_sub(next - now)
        };
        self.times.clear();
        self.times.extend([before, now, next]);
        let mut knot = next;
        while self.times.len() < MAX_KNOTS {
            knot = self.next_knot(knot);
            if knot + least >= limit {
                break;
            }
            self.times.push(knot);
        }
        let full = self.times.len() == MAX_KNOTS;
        if !full && limit > self.times[self.times.len() - 1] {
            self.times.push(limit);
        }

        let track = &self.paths.tracks[index];
        let curve = &self.curves[index];
        let [floor, ceiling] = walls(track)[axis].map(|wall| wall / GRID[axis]);
        self.paced.clear();
        self.path.clear();
        self.bounds.clear();
        for &t in &self.times {
            let stated = self.paths.place(track, t)[axis] / GRID[axis];
            // In steps and in paces, so that one weight does for a slow
            // movement and a fast one: at a steady walk everything is one.
            self.paced.push((t as f64 - before as f64) / movement.pace);
            self.path.push(stated);
            // The walls bound it too, unless the stream is already past them.
            self.bounds.push([
                (stated - REACH).max(floor.min(stated)),
                (stated + REACH).min(ceiling.max(stated)),
            ]);
        }
        let stated = self.path[2];
        self.path[0] += curve.before[axis];
        self.path[1] += curve.off[axis];
        // What it did on the other side of a jump is not how it moves.
        let since = self.paths.corners.partition_point(|&at| at <= before);
        let until = self.paths.corners.partition_point(|&at| at < now);
        let barred = (since.saturating_sub(1)..until).any(|i| track.points[i].barred);
        let leaps = &self.finder.leaps;
        if barred || leaps.iter().any(|leap| leap.0 < now && leap.1 > before) {
            self.path[0] = self.path[1];
        }
        let fixed_end = stop.is_some() && !full;
        self.solver
            .least_acceleration(&self.paced, &mut self.path, &self.bounds, fixed_end)
            .then(|| self.path[2] - stated)
    }

    /// Have a payload state what is drawn of the objects, not their path as it
    /// states it.
    fn rewrite(&mut self, meta: &mut RMetadataFrame) {
        for event in meta.events.iter_mut() {
            let drawn = self.drawn_of(event.id);
            if let Some((place, ramp)) = drawn {
                place_event(event, &place, ramp);
            }
        }
        // An object this payload leaves out.
        let Some(sample_pos) = meta.events.first().map(|event| event.sample_pos) else {
            return;
        };
        let others = meta.events.len();
        for index in 0..self.stated.len() {
            let id = self.stated[index].event.id;
            if meta.events[..others].iter().all(|event| event.id != id)
                && self.drawn_of(id).is_some()
            {
                self.spare_events.make_room(&mut meta.events);
                meta.events.push(self.told(index, sample_pos));
            }
        }
    }

    /// The update of this knot for object `id`, when there is one.
    fn drawn_of(&self, id: u32) -> Option<(Place, u32)> {
        self.track(id).and_then(|index| self.curves[index].update)
    }

    /// What an update added at this knot says of the object at `index` in
    /// [`Self::stated`]: what is drawn of it, or else what the stream states.
    fn told(&self, index: usize, sample_pos: u64) -> REvent {
        let mut event = self.stated[index].event.clone();
        event.sample_pos = sample_pos;
        if let Some((place, ramp)) = self.drawn_of(event.id) {
            place_event(&mut event, &place, ramp);
        }
        event
    }

    /// Put a payload in `metadata` for a knot the stream states nothing on. It
    /// says of every object what the stream last stated, which leaves it as it
    /// is, but for those with an update.
    fn insert(
        &mut self,
        metadata: &mut RVec<RMetadataFrame>,
        index: usize,
        now: u64,
        start: u64,
        ramp: u32,
    ) {
        let clock = self.bridge_clock;
        let mut events = self.spare_events.take();
        let date = now.wrapping_add(clock);
        // (One that is not followed is not drawn: left out, it stays as it is.)
        let followed = |index: &usize| self.track(self.stated[*index].event.id).is_some();
        let stated = (0..self.stated.len()).filter(followed);
        events.extend(stated.map(|index| self.told(index, date)));
        let mut channel_gains = self.spare_gains.take();
        channel_gains.extend(self.gains.iter().copied());
        let meta = RMetadataFrame {
            events,
            object_channels: RVec::new(),
            channel_gains,
            name_updates: RVec::new(),
            sample_pos: start.wrapping_add(clock),
            ramp_duration: ramp,
        };
        self.spare_lists.make_room(metadata);
        metadata.insert(index, meta);
    }
}

/// A few empty lists kept for their memory, those with the most room.
struct Spare<T>(Vec<RVec<T>>);

impl<T> Default for Spare<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Spare<T> {
    fn keep(&mut self, mut list: RVec<T>) {
        // (One without memory would take the place of one with some.)
        if list.capacity() == 0 {
            return;
        }
        list.clear();
        if self.0.len() < MADE {
            self.0.push(list);
        } else if let Some(least) = self.0.iter_mut().min_by_key(|kept| kept.capacity())
            && least.capacity() < list.capacity()
        {
            *least = list;
        }
    }

    /// An empty list, the one with the most room: a small one would have to
    /// grow, each time anew.
    fn take(&mut self) -> RVec<T> {
        let roomiest = (0..self.0.len()).max_by_key(|&index| self.0[index].capacity());
        roomiest.map_or_else(RVec::new, |index| self.0.swap_remove(index))
    }

    /// Room for one more in a list the bridge made, which has some for no more
    /// than what the stream states.
    fn make_room(&mut self, list: &mut RVec<T>) {
        if list.len() == list.capacity() {
            let mut roomy = self.take();
            roomy.extend(list.drain(..));
            self.keep(std::mem::replace(list, roomy));
        }
    }
}

/// Where an event sends its object.
fn place_of(event: &REvent) -> Place {
    let ([x, y, z], [w, d, h]) = (event.pos, event.size);
    [x, y, z, w, d, h]
}

/// Have an event send its object to `place` instead.
fn place_event(event: &mut REvent, place: &Place, ramp: u32) {
    let [x, y, z, w, d, h] = *place;
    event.has_pos = true;
    event.pos = [x, y, z];
    event.size = [w, d, h];
    event.ramp_duration = ramp;
}

#[cfg(test)]
mod tests;
