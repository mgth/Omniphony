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
//! - every gain, and every size but for what it changes by in a millisecond,
//!   and where an object goes back to its path: it may take as long;
//! - what is on the other side of a jump, a silence, a segment or a reset.

#[cfg(test)]
mod contract_tests;
mod movement;
mod path;
mod solver;

use crate::decode_step::DecodedPacket;
use abi_stable::std_types::RVec;
use bridge_api::{RChannelLabel, RDecodedFrame, REvent, RMetadataFrame, RObjectChannel};
use movement::{Finder, LONGEST_HOLD, Seen};
use path::{GRID, Paths, Place, Track, same_place};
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

/// Updates noted and not released yet, at most: the shortest access units are
/// 600 to the half second. With more, frames are left as they are until those
/// there was no room for are released.
const MAX_TO_COME: usize = 2048;

/// Breaks noted and not released yet, at most. With more, frames are left as
/// they are until the last.
const MAX_BREAKS: usize = 64;

/// What drawing may cost, in the solver's units of work: so much a second of
/// audio, a tenth of a desktop core's or a little more, and so much in a row. A film measured
/// took less than a hundredth of it, 32 objects all on their way at once take
/// half at most. Past that, those there is nothing left for are given back to
/// the stream until there is.
///
/// Following the stream has as much, on its own: past that, a payload is not
/// followed.
const WORK_A_SECOND: u64 = 10_000_000;
const WORK_IN_A_ROW: u64 = 250_000;

/// The work that so many samples cover. At no rate, they last no time.
fn covered(samples: u32, rate: u32) -> u64 {
    let work = u64::from(samples) * WORK_A_SECOND;
    work.checked_div(u64::from(rate)).unwrap_or(0)
}

/// The room a list may have and be kept for its memory: the objects of a
/// presentation, stated twice over.
const MAX_ROOM: usize = 4 * MAX_OBJECTS;

/// The latest of the dates added to it, enough of them to tell whether the
/// renderer has more than [`HELD`] updates to hold.
#[derive(Clone, Copy, Default)]
struct Latest {
    dates: [u64; HELD + 1],
}

impl Latest {
    fn add(&mut self, at: u64) {
        if let Some(first) = self.dates.iter_mut().min()
            && *first < at
        {
            *first = at;
        }
    }

    /// Whether more than [`HELD`] of them come after `now`.
    fn too_many_after(&self, now: u64) -> bool {
        self.dates.iter().all(|&at| at > now)
    }
}

/// What is drawn of one object.
#[derive(Clone, Copy, Debug, Default)]
struct Curve {
    /// How far it is from the path stated on each axis, in steps: at the last
    /// knot, and at the one before.
    off: [f64; 3],
    before: [f64; 3],
    /// It is being taken along the path drawn: from where it was at the last
    /// knot, to where it is at the next.
    drawn: bool,
    from: Place,
    next: Place,
    /// What the update of this knot says, when there is one for it.
    update: Option<(Place, u32)>,
    /// Where the stream last sent it, when, and when it was to be there.
    to: Place,
    sent: u64,
    end: u64,
}

impl Curve {
    /// The update that gives the object back to the stream at `now`, `part` of
    /// the way from the last knot to the next: it goes where the stream sends
    /// it, and what it is off its path is taken back to nothing on the way.
    ///
    /// One update has one ramp, for all the axes. That of the stream does it
    /// without a change to the stream's own movement, but may have next to
    /// nothing left. A longer one, up to what [`RETURN`] takes, holds that
    /// movement back: only as long as no axis is further off for it than the
    /// furthest is now. The object is then never faster than the stream moves
    /// it and [`RETURN`] together. (Its size takes as long.)
    fn let_go(&self, now: u64, part: f64, rate: u32) -> (Place, u32) {
        let furthest = furthest(self.off_at(part));
        let own = self.end.saturating_sub(now) as f64;
        let mut ramp = (furthest / RETURN * f64::from(rate)).ceil();
        let there = self.place_at(part);
        for (axis, step) in GRID.iter().enumerate() {
            let left = (self.to[axis] - there[axis]).abs() / step;
            // (Where the stream has it there already, nothing is held back.)
            if own > 0.0 && left > furthest {
                ramp = ramp.min(own * left / (left - furthest));
            }
        }
        (self.to, ramp.max(own) as u32)
    }

    /// The stream sends it to `to` at `at`. (Not always in the order of the
    /// dates.)
    fn send(&mut self, to: Place, at: u64, ramp: u32) {
        if at < self.sent {
            return;
        }
        self.sent = at;
        // Sent there already, it keeps its ramp.
        if !same_place(&self.to, &to) || self.end == 0 {
            self.to = to;
            self.end = at + u64::from(ramp);
        }
    }

    /// Where it is, being drawn, `part` of the way from the last knot to the
    /// next.
    fn place_at(&self, part: f64) -> Place {
        std::array::from_fn(|i| self.from[i] + (self.next[i] - self.from[i]) * part)
    }

    /// How far it is from the path stated, `part` of the way from the last
    /// knot to the next.
    fn off_at(&self, part: f64) -> [f64; 3] {
        std::array::from_fn(|axis| self.before[axis] + (self.off[axis] - self.before[axis]) * part)
    }
}

/// A channel an object is declared to have. What is heard is the channel, and
/// so is what is kept here: nothing outlives a change of hands.
#[derive(Clone, Copy, Debug)]
struct Holder {
    id: u32,
    channel: usize,
    /// The gain the stream last stated for the channel since the object has it,
    /// and when: none known, no update can be added for it.
    gain: Option<(i8, u64)>,
    /// No other object has the channel, and the object no other channel that
    /// comes first: what it is told is all the channel is.
    alone: bool,
}

/// Where the stream breaks off.
#[derive(Clone, Copy, Debug)]
struct Break {
    at: u64,
    /// The renderer starts anew there, with a segment, a reset or a rate:
    /// nothing of what it was told before holds, or may be told after.
    anew: bool,
}

#[cfg(test)]
thread_local! {
    /// The most the objects were drawn in one frame, on this thread.
    static MOST_DRAWN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Which payloads of a frame are not the stream's but made here.
#[derive(Clone, Copy, Debug, Default)]
pub struct Made {
    at: [usize; MADE],
    count: usize,
}

impl Made {
    /// One is made at `index`, before those that follow.
    fn insert(&mut self, index: usize) {
        for at in &mut self.at[..self.count] {
            *at += usize::from(*at >= index);
        }
        if let Some(at) = self.at.get_mut(self.count) {
            *at = index;
            self.count += 1;
        }
    }

    pub fn contains(&self, index: usize) -> bool {
        self.at[..self.count].contains(&index)
    }
}

/// See the [module docs](self).
#[derive(Default)]
pub struct ObjectCurves {
    paths: Paths,
    /// One for each of [`Paths::tracks`].
    curves: Vec<Curve>,
    /// Those noted and not released, in order.
    breaks: VecDeque<Break>,
    /// Frames that start before this are left as they are: something that
    /// comes before it is not known.
    unknown_until: u64,
    /// The next packet is not the first of the stream.
    joining: bool,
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
    /// The rate of the frame being released: that of the renderer. A frame that
    /// states none is at the one before it, there as here.
    rate: u32,
    /// What a noted frame is compared to the one before for.
    noted_rate: u32,
    labels: Vec<RChannelLabel>,
    channels: Vec<RObjectChannel>,
    /// The objects declared as of what is released, in the order of their
    /// channels, with all that is kept of what the stream states beside their
    /// paths. An update added is for the ones being drawn, and says nothing of
    /// the others: left out, they stay as they are.
    holders: Vec<Holder>,
    /// A declaration on its way there.
    declared: Vec<Holder>,
    /// A packet has gone by as it is since the last frame released: what it
    /// states is only known in part.
    passed_by: bool,
    /// The dates of the updates released already.
    held: Latest,
    /// The start of the frame each update noted and not released yet comes
    /// with, and its date.
    to_come: VecDeque<(u64, u64)>,
    /// How many there are after the first `before_uncounted` of these and
    /// before the others, that there was no room for.
    uncounted: usize,
    before_uncounted: usize,
    /// The dates of a frame's own updates, and of those that redrawing it would
    /// add.
    own: Vec<u64>,
    added: Vec<u64>,
    /// The bridge's clock less this one.
    bridge_clock: u64,
    finder: Finder,
    solver: Solver,
    /// What drawing has cost that the audio played since does not cover.
    work: u64,
    times: Vec<u64>,
    paced: Vec<f64>,
    /// The memory of frames already rendered, to make the updates from.
    spare_events: Spare<REvent>,
    spare_lists: Spare<RMetadataFrame>,
    /// Those of the frame last gone through.
    made: Made,
    given_back: Option<(usize, Made)>,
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
    let mut ids = [0; MAX_OBJECTS];
    let ids = &mut ids[..events.len()];
    ids.iter_mut()
        .zip(events)
        .for_each(|(id, event)| *id = event.id);
    ids.sort_unstable();
    let most = ids.chunk_by(|a, b| a == b).map(<[u32]>::len).max();
    most.unwrap_or(0)
}

/// The rate a frame states, or the one `before` it when it states none.
fn or_as_before(rate: u32, before: u32) -> u32 {
    if rate == 0 { before } else { rate }
}

/// How far `off` is on the axis where it is the most.
fn furthest(off: [f64; 3]) -> f64 {
    off.into_iter().fold(0.0, |most, off| most.max(off.abs()))
}

/// The room on each axis. An object below the listener has gone through the
/// floor, and only such a one may.
fn walls(track: &Track) -> [[f64; 2]; 3] {
    let floor = if track.below { -1.0 } else { 0.0 };
    [[-1.0, 1.0], [-1.0, 1.0], [floor, 1.0]]
}

impl ObjectCurves {
    /// For a renderer at `rate`, which it keeps through frames that state none.
    pub fn new(rate: u32) -> Self {
        Self {
            rate,
            noted_rate: rate,
            ..Self::default()
        }
    }

    /// Take a stream up in the middle, with the objects `declared` to the
    /// renderer by then: it may hold updates that this knows nothing of. They
    /// are all due within a second, and until then frames are left as they are.
    pub fn joining(rate: u32, declared: &[(u32, usize)]) -> Self {
        // (Too many to follow, they are none.)
        let declared = declared.iter().filter(|_| declared.len() <= MAX_OBJECTS);
        let channel = |channel: usize| u32::try_from(channel).unwrap_or(u32::MAX);
        let channels = declared.map(|&(id, at)| RObjectChannel {
            id,
            channel: channel(at),
        });
        let mut joining = Self {
            joining: true,
            channels: channels.collect(),
            ..Self::new(rate)
        };
        // (As after a break.)
        joining.paths.settled = u64::MAX;
        joining
    }

    /// Forget everything: the next packet noted and released starts a stream.
    pub fn clear(&mut self) {
        self.paths.clear();
        self.curves.clear();
        self.breaks.clear();
        self.noted = 0;
        self.noted_rate = self.rate;
        self.latest = 0;
        self.released = 0;
        self.knot = None;
        self.last_knot = 0;
        self.drawn = None;
        self.labels.clear();
        self.channels.clear();
        self.holders.clear();
        self.passed_by = false;
        self.unknown_until = 0;
        self.joining = false;
        self.held = Latest::default();
        self.work = 0;
        self.to_come.clear();
        self.uncounted = 0;
        self.before_uncounted = 0;
    }

    /// What is kept of a stream: of each kind, how many there are, and how many
    /// there can be whatever the stream does. (The dates and the scratch lists
    /// not named here are as long as one of these, or of a fixed length.)
    pub fn kept(&self) -> [(&'static str, usize, usize); 14] {
        let (events, lists) = (&self.spare_events, &self.spare_lists);
        let spare = events.0.len().max(lists.0.len());
        let room = events.room().max(lists.room());
        let points = self.paths.tracks.iter().map(|track| track.points.len());
        let points = points.max().unwrap_or(0);
        // (Where there is room for one more object, a payload may state as many
        // again.)
        [
            ("breaks", self.breaks.len(), MAX_BREAKS),
            ("updates to come", self.to_come.len(), MAX_TO_COME),
            ("updates to add", self.added.len(), MAX_BREAKS + HELD + 1),
            ("updates of a frame", self.own.len(), MADE * (HELD + 1)),
            ("objects declared", self.holders.len(), MAX_OBJECTS),
            ("objects declared ahead", self.channels.len(), MAX_OBJECTS),
            ("objects followed", self.curves.len(), 2 * MAX_OBJECTS),
            ("corners", self.paths.corners.len(), path::MAX_CORNERS),
            ("starts", self.paths.starts.len(), path::MAX_CORNERS),
            ("points of an object", points, path::MAX_CORNERS),
            ("labels", self.labels.len(), MAX_ROOM),
            ("spare paths", self.paths.spare.len(), 2 * MAX_OBJECTS),
            ("spare lists", spare, MADE),
            ("room in a spare list", room, MAX_ROOM),
        ]
    }

    /// Whether an object is being drawn, or was in the last two seconds: a
    /// scene's movements come and go.
    pub fn at_work(&self) -> bool {
        self.drawn
            .is_some_and(|at| self.released < at + 2 * u64::from(self.rate))
    }

    /// Take in what a packet that has just been decoded states.
    pub fn note(&mut self, packet: &DecodedPacket) {
        if packet.result.did_reset {
            self.break_off(self.noted, true);
            // It declares the objects again, if only as they were.
            self.channels.clear();
        }
        // Its frames are not rendered.
        if !packet.result.error_message.is_empty() {
            return;
        }
        for frame in packet.result.frames.iter() {
            self.note_frame(frame);
        }
    }

    fn note_frame(&mut self, frame: &RDecodedFrame) {
        let start = self.noted;
        self.noted += u64::from(frame.sample_count);
        let rate = or_as_before(frame.sampling_frequency, self.noted_rate);
        let covered = covered(frame.sample_count, rate);
        // (What little is done past the cap is not owed for ever.)
        let work = self.paths.work.min(2 * WORK_IN_A_ROW);
        self.paths.work = work.saturating_sub(covered);
        let anew = frame.is_new_segment || rate != self.noted_rate;
        if frame.is_new_segment {
            self.channels.clear();
        }
        if anew || frame.channel_labels[..] != self.labels[..] {
            self.break_off(start, anew);
            self.noted_rate = rate;
            self.labels.clear();
            // (More than there can be are new ones each time.)
            if frame.channel_labels.len() <= MAX_ROOM {
                self.labels.extend_from_slice(&frame.channel_labels);
            }
        }
        if std::mem::take(&mut self.joining) {
            // What is stated until then may be older than what is not known.
            let at = start + u64::from(self.noted_rate);
            self.breaks.push_back(Break { at, anew: true });
            self.unknown_until = at;
        }
        for at in dates(frame, start, self.noted_rate) {
            if self.to_come.len() >= MAX_TO_COME {
                // All but those before the first there was no room for.
                if self.uncounted == 0 {
                    self.before_uncounted = self.to_come.len();
                }
                self.uncounted += self.to_come.len() - self.before_uncounted;
                self.to_come.truncate(self.before_uncounted);
            }
            if self.to_come.len() < MAX_TO_COME {
                self.to_come.push_back((start, at));
            } else {
                self.uncounted += 1;
            }
        }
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
                // (Too many to follow, they are a new declaration each time.)
                if declared.len() <= MAX_OBJECTS {
                    self.channels.extend(declared.iter().copied());
                }
            }
            // The gain of a fixed channel, for one an object has: nothing is
            // added over it. (A list too long to look through is no better.)
            if !meta.channel_gains.is_empty()
                && (meta.channel_gains.len() > MAX_OBJECTS
                    || meta
                        .channel_gains
                        .iter()
                        .any(|gain| self.channels.iter().any(|c| c.channel == gain.channel)))
            {
                self.break_off(start, false);
            }
            let Some(first) = meta.events.first() else {
                continue;
            };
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
                || rate == 0
                || meta.events.len() > MAX_OBJECTS
                || self.paths.tracks.len() > MAX_OBJECTS
                || !self.paths.state(
                    at,
                    first.ramp_duration,
                    f64::from(first.ramp_duration) < LEAST_KNOT * f64::from(rate),
                    &meta.events,
                )
            {
                self.paths.stated = true;
                self.break_off(earliest, false);
            }
        }
        self.curves
            .resize(self.paths.tracks.len(), Curve::default());
    }

    fn break_off(&mut self, at: u64, anew: bool) {
        if !self.paths.break_off(at, anew) && !anew {
            return;
        }
        let full = self.breaks.len() >= MAX_BREAKS;
        let index = self.breaks.partition_point(|b| b.at <= at);
        match self.breaks.back_mut() {
            // What was stated before may not hold after those that are missing.
            Some(last) if full => {
                last.at = last.at.max(at);
                last.anew = true;
                self.unknown_until = last.at;
            }
            _ => match index.checked_sub(1).map(|index| &mut self.breaks[index]) {
                Some(before) if before.at == at => before.anew |= anew,
                _ => self.breaks.insert(index, Break { at, anew }),
            },
        }
    }

    /// Nothing is drawn from here until the objects' places are known again. What the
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
    /// are neither noted nor rendered.) The objects `declared` to the renderer
    /// before it, each with its channel, are the ones updates are added for.
    pub fn release(&mut self, frame: &mut RDecodedFrame, declared: &[(u32, usize)]) {
        self.made = Made::default();
        // (Which a segment that starts empties.)
        let declared = declared.iter().filter(|_| !frame.is_new_segment);
        if self.read_declaration(declared.copied()) {
            self.take_declaration();
        }
        let start = self.released;
        self.released += u64::from(frame.sample_count);
        self.rate = or_as_before(frame.sampling_frequency, self.rate);
        let covered = covered(frame.sample_count, self.rate);
        self.work = self.work.saturating_sub(covered);
        let anew = |b: &Break| b.anew && b.at <= start;
        if let Some(last) = self.breaks.iter().rposition(anew) {
            self.breaks.drain(..=last);
            self.forget_objects();
            self.held = Latest::default();
            self.passed_by = false;
        }
        if self.idle() {
            // Nothing is drawn to forget them, and there is only so much room.
            self.knot = None;
            self.forget_before(start);
        }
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
        self.no_longer_to_come(own);
        dates(frame, start, self.rate).for_each(|at| self.held.add(at));
    }

    /// The payloads the frame last [released](Self::release) was given.
    pub fn made(&self) -> Made {
        self.made
    }

    /// `own` updates noted are released.
    fn no_longer_to_come(&mut self, own: usize) {
        let mut own = own;
        if self.uncounted > 0 {
            let before = own.min(self.before_uncounted);
            self.to_come.drain(..before);
            self.before_uncounted -= before;
            let uncounted = (own - before).min(self.uncounted);
            self.uncounted -= uncounted;
            own -= before + uncounted;
        }
        self.to_come.drain(..own.min(self.to_come.len()));
    }

    /// Nothing can be drawn in the frame being released: no object is followed,
    /// or nothing ever told how long it lasts.
    fn idle(&self) -> bool {
        self.rate == 0 || self.paths.tracks.is_empty()
    }

    /// Whether the renderer would have more updates of an object to hold than
    /// it can, now or in a frame to come, were `frame` redrawn: with a knot
    /// everywhere [`Self::next_knot`] would put one.
    fn crowded(&mut self, start: u64, frame: &RDecodedFrame) -> bool {
        self.added.clear();
        if self.idle() {
            return false;
        }
        // One more may be added on the first sample, where nothing is held.
        let own = stating(frame);
        if own >= MADE || self.uncounted > 0 || start < self.unknown_until {
            return true;
        }
        // Objects on their way back to their paths are still work, and there
        // are frames that last no time. Nor is a list of any length kept.
        if self.work >= 2 * WORK_IN_A_ROW || frame.metadata.len() > MAX_ROOM / 2 {
            return true;
        }
        self.own.clear();
        self.own.extend(dates(frame, start, self.rate));
        let last = self.released.saturating_sub(1);
        let last = self.own.iter().copied().fold(last, u64::max);
        // What comes with the frames until then is to be known.
        if last > self.noted {
            return true;
        }
        // A break not known of in time gives the objects back beside them.
        let breaks = self.breaks.iter().filter(|b| b.at <= last);
        self.added.extend(breaks.map(|_| last));
        let mut knot = self.knot.into_iter().chain(self.own.iter().copied()).min();
        while let Some(now) = knot.filter(|&now| now <= last) {
            if now > start && !self.own.contains(&now) {
                self.added.push(now);
            }
            if self.added.len() > HELD {
                return true;
            }
            knot = Some(self.next_knot(now));
        }
        own + self.added.len() >= MADE || !self.room_for_added(start)
    }

    /// Whether the renderer can hold the updates `added` in the frame that
    /// starts at `start`, in it and in those to come: beside the ones it holds
    /// already, and the stream's own.
    fn room_for_added(&mut self, start: u64) -> bool {
        let last = self.added.iter().copied().max().unwrap_or(0);
        let mut latest = self.held;
        self.added.iter().for_each(|&at| latest.add(at));
        let mut frame = start;
        for &(with, at) in &self.to_come {
            self.work += 1;
            // All that comes with a frame, then the next frame.
            if with > frame {
                if latest.too_many_after(frame) {
                    return false;
                }
                if with >= last {
                    return true;
                }
                frame = with;
            }
            latest.add(at);
        }
        self.uncounted == 0 && !latest.too_many_after(frame)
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
        // From a payload that gives the channels to others on, what is stated
        // is not for those they are taken from.
        let theirs = metadata.iter().position(|meta| self.changes_hands(meta));
        let theirs = theirs.unwrap_or(metadata.len());
        let index = index.min(theirs);
        self.state_gains(start, metadata);
        for meta in &metadata[..theirs] {
            self.state_objects(meta, start, rate, now);
        }
        self.added.clear();
        self.added.push(now);
        if self.let_go(now) && (now == start || self.room_for_added(start)) {
            self.insert(metadata, index, now, start, 0);
        }
    }

    /// Stop at a packet, noted, that is rendered as it is: give every object back to
    /// the stream on its first sample, and forget everything. False when the
    /// packet has no sample to do it on: the next one is to be given too, or
    /// released if the drawing is to go on after all.
    #[must_use]
    pub fn stop(&mut self, packet: &mut DecodedPacket, declared: &[(u32, usize)]) -> bool {
        self.made = Made::default();
        self.given_back = None;
        if !packet.result.error_message.is_empty() {
            return false;
        }
        let start = self.released;
        if self.read_declaration(declared.iter().copied()) {
            self.take_declaration();
        }
        // What starts anew has nothing to be given back.
        let mut anew =
            packet.result.did_reset || self.breaks.iter().any(|b| b.anew && b.at <= start);
        let rate = self.rate;
        let mut first = None;
        for (index, frame) in packet.result.frames.iter_mut().enumerate() {
            let own = or_as_before(frame.sampling_frequency, rate);
            anew |= frame.is_new_segment || (rate != 0 && own != rate);
            if frame.sample_count > 0 {
                first = Some((index, frame));
                break;
            }
            self.pass_by(start, frame);
            self.note_given_back(index);
        }
        match first {
            Some((index, frame)) if !anew => {
                if let Some(meta) = frame.metadata.first() {
                    self.bridge_clock = meta.sample_pos.wrapping_sub(start);
                }
                self.give_back(start, &mut frame.metadata);
                self.note_given_back(index);
            }
            None if !anew => return false,
            _ => {}
        }
        self.clear();
        true
    }

    /// The frame of the packet last [stopped at](Self::stop) that gives the
    /// objects back, and the payload it was given for that.
    pub fn given_back(&self) -> Option<(usize, Made)> {
        self.given_back
    }

    /// (Given back once, they are not again.)
    fn note_given_back(&mut self, frame: usize) {
        if self.given_back.is_none() && self.made.count > 0 {
            self.given_back = Some((frame, self.made));
        }
    }

    /// Take in a frame without a sample that is rendered as it is, at `start`,
    /// before the objects are given back.
    fn pass_by(&mut self, start: u64, frame: &mut RDecodedFrame) {
        let rate = or_as_before(frame.sampling_frequency, self.rate);
        // (Before one is added.)
        let own = dates(frame, start, rate).count();
        // What is given back on the first sample comes after it.
        let until = start.max(self.last_knot) + 1;
        self.state_gains(start, &frame.metadata);
        let mut index = 0;
        while index < frame.metadata.len() {
            index += usize::from(self.hand_over(start, &mut frame.metadata, index));
            self.state(&frame.metadata[index], start, rate, until);
            index += 1;
        }
        self.no_longer_to_come(own);
        dates(frame, start, rate).for_each(|at| self.held.add(at));
        self.passed_by = true;
    }

    /// Take in what a payload of the stream states, in a frame that starts at
    /// `start`: of the objects, what is due before `until`.
    fn state(&mut self, meta: &RMetadataFrame, start: u64, rate: u32, until: u64) {
        if self.changes_hands(meta) {
            self.take_declaration();
        }
        self.state_objects(meta, start, rate, until);
    }

    /// Whether `meta` declares other objects than those declared, or on other
    /// channels: [`Self::take_declaration`] is then to be called.
    fn changes_hands(&mut self, meta: &RMetadataFrame) -> bool {
        let objects = meta.object_channels.iter();
        !meta.object_channels.is_empty()
            && self.read_declaration(objects.map(|object| (object.id, object.channel as usize)))
    }

    /// Read a declaration of objects, each with its channel: whether it is not
    /// the one that holds. Too many to follow are none.
    fn read_declaration(&mut self, objects: impl Iterator<Item = (u32, usize)>) -> bool {
        self.declared.clear();
        let objects = objects.take(MAX_OBJECTS + 1);
        self.declared.extend(objects.map(|(id, channel)| Holder {
            id,
            channel,
            gain: None,
            alone: true,
        }));
        if self.declared.len() > MAX_OBJECTS {
            self.declared.clear();
        }
        // (As the engine sorts it: of its channels, an object has the first.)
        self.declared
            .sort_unstable_by_key(|holder| (holder.channel, holder.id));
        let same = |(a, b): (&Holder, &Holder)| (a.id, a.channel) == (b.id, b.channel);
        self.declared.len() != self.holders.len()
            || !self.declared.iter().zip(&self.holders).all(same)
    }

    /// The declaration read holds from here on. (What the channels are left with
    /// is not known here: an object is drawn once its place is known again.)
    fn take_declaration(&mut self) {
        for index in 0..self.declared.len() {
            let Holder { id, channel, .. } = self.declared[index];
            let shared = |other: &Holder| other.channel == channel;
            let before = index.checked_sub(1).map(|before| &self.declared[before]);
            let shares = before.is_some_and(shared)
                || self.declared.get(index + 1).is_some_and(shared)
                || self.declared[..index].iter().any(|other| other.id == id);
            self.declared[index].alone = !shares;
        }
        std::mem::swap(&mut self.holders, &mut self.declared);
    }

    /// Before the payload at `index` gives channels to other objects, have the
    /// ones being drawn leave theirs where the stream has them. (Known of in
    /// time, that was done on the sample before.) Returns whether there is a
    /// payload more, before it.
    fn hand_over(&mut self, start: u64, metadata: &mut RVec<RMetadataFrame>, index: usize) -> bool {
        if !self.curves.iter().any(|curve| curve.drawn) || !self.changes_hands(&metadata[index]) {
            return false;
        }
        let now = start.max(self.last_knot);
        self.let_go(now) && self.insert(metadata, index, now, start, 0)
    }

    /// The gains `metadata` states for channels as fixed ones, in a frame that
    /// starts at `start`: they are due there whatever the date of the payload.
    fn state_gains(&mut self, start: u64, metadata: &[RMetadataFrame]) {
        for gain in metadata.iter().flat_map(|meta| meta.channel_gains.iter()) {
            let channel = gain.channel as usize;
            let holders = self.holders.iter_mut();
            // (Over one due later: that one is played on its own date.)
            holders
                .filter(|holder| holder.channel == channel)
                .for_each(|holder| holder.gain = Some((gain.gain_db, start)));
        }
    }

    fn state_gain(&mut self, channel: usize, gain: i8, at: u64) {
        let holders = self.holders.iter_mut();
        for holder in holders.filter(|holder| holder.channel == channel) {
            // (Not always in the order of the dates.)
            if holder.gain.is_none_or(|(_, since)| since <= at) {
                holder.gain = Some((gain, at));
            }
        }
    }

    /// The channel of object `id`, when an update may be added for it.
    fn holder(&self, id: u32) -> Option<&Holder> {
        let holder = self.holders.iter().find(|holder| holder.id == id);
        holder.filter(|holder| holder.alone && holder.gain.is_some())
    }

    fn state_objects(&mut self, meta: &RMetadataFrame, start: u64, rate: u32, until: u64) {
        for event in meta.events.iter() {
            let at = due(event, meta.sample_pos, start, rate);
            // (The renderer takes in nothing of an object not declared.)
            let holder = self.holders.iter().find(|holder| holder.id == event.id);
            let Some(channel) = holder.map(|holder| holder.channel).filter(|_| at < until) else {
                continue;
            };
            self.state_gain(channel, event.gain_db, at);
            if event.has_pos
                && let Some(track) = self.track(event.id)
            {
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
        }
        self.spare_lists.keep(list);
    }

    fn release_frame(&mut self, start: u64, frame: &mut RDecodedFrame) {
        let end = self.released;
        let anew = self.breaks.iter().find(|b| b.anew);
        let anew = anew.map_or(u64::MAX, |b| b.at);
        let rate = self.rate;
        self.state_gains(start, &frame.metadata);
        if self.idle() {
            for meta in frame.metadata.iter() {
                self.state(meta, start, rate, u64::MAX);
            }
            return;
        }
        let mut index = 0;
        #[cfg(test)]
        let mut drawn = 0;
        loop {
            let payload = if index < frame.metadata.len() {
                index += usize::from(self.hand_over(start, &mut frame.metadata, index));
                let meta = &frame.metadata[index];
                let Some(first) = meta.events.first() else {
                    self.state(meta, start, rate, u64::MAX);
                    index += 1;
                    continue;
                };
                Some(due(first, meta.sample_pos, start, rate))
            } else {
                None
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
                // The renderer has started anew by then: it is never played.
                index += 1;
                continue;
            }
            if let Some(broken) = self.breaks.front().copied().filter(|b| b.at <= now) {
                self.breaks.pop_front();
                // The objects have been given back on the sample before, but
                // when the break was not known of yet: it is done there, not at
                // `now`, or it would undo what is stated in between.
                let now = broken.at.max(start).max(self.last_knot);
                if self.let_go(now) && self.insert(&mut frame.metadata, index, now, start, 0) {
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
            #[cfg(test)]
            {
                drawn += 1;
                MOST_DRAWN.set(drawn.max(MOST_DRAWN.get()));
            }
            if on_payload {
                self.rewrite(&mut frame.metadata[index]);
            } else if let Some(ramp) = ramp {
                index += usize::from(self.insert(&mut frame.metadata, index, now, start, ramp));
                continue;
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
            curve.update = curve.drawn.then(|| curve.let_go(now, part, self.rate));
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
                curve.next = curve.place_at(part);
            }
        }
        self.forget_before(now);
        let next = self.next_knot(now);
        let seen = Seen {
            now,
            until: self.noted.max(next),
            rate,
        };
        let mut any = false;
        for index in 0..self.curves.len() {
            // Nobody hears one that is not declared, and one that shares its
            // channel is not alone to say where that is.
            if self.holder(self.paths.tracks[index].id).is_none() {
                self.curves[index] = Curve::default();
                continue;
            }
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

    /// Forget what is too long before `now` to tell how an object moves.
    fn forget_before(&mut self, now: u64) {
        let looked_at = (2.0 * LONGEST_HOLD * f64::from(self.rate.max(1))) as u64;
        self.paths.forget_before(now.saturating_sub(looked_at));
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
        let after = self
            .breaks
            .partition_point(|b| b.at.saturating_sub(1) <= now);
        let before_break = self.breaks.get(after).map(|b| b.at - 1);
        let start = start.into_iter().chain(before_break).min();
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
        // (With nothing left to draw it with, an object goes back to the path
        // stated along that path.)
        let spent = self.work >= WORK_IN_A_ROW;
        if (lately && !spent) || curve.off != off {
            // The interval the knot is in, and the first one after it that
            // nothing may be drawn in.
            let here = self
                .paths
                .corners
                .partition_point(|&at| at <= now)
                .saturating_sub(1);
            self.finder.look_at(&self.paths, track, seen);
            // (A corner looked at costs a third of a unit.)
            self.work += track.points.len() as u64 / 3;
            let bar = (here..track.points.len()).find(|&i| track.points[i].barred);
            let bar = bar.map(|i| self.paths.corners[i]);
            let leap = self.finder.leaps.iter().find(|leap| leap.1 > now);
            let bar = bar.into_iter().chain(leap.map(|leap| leap.0)).min();
            // A jump is made as stated, to the sample.
            barred = bar.is_some_and(|bar| bar <= now);
            if !barred {
                for (axis, off) in off.iter_mut().enumerate() {
                    let track = &self.paths.tracks[index];
                    let movement = if spent {
                        None
                    } else {
                        self.finder.movement(&self.paths, track, axis, seen)
                    };
                    let drawn = movement.and_then(|movement| {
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
            // would last to the next knot. (Unless that is there.)
            let least = (LEAST_KNOT * seen.rate) as u64;
            let corner = self.paths.corners.partition_point(|&at| at < next);
            let end = (corner + 1..track.points.len())
                .take_while(|&i| {
                    !track.points[corner].turn
                        && !track.points[i - 1].barred
                        && self.paths.corners[i] <= next + least
                })
                .find(|&i| track.points[i].turn)
                .filter(|&i| self.next_knot(next) > self.paths.corners[i]);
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
            Some(if breaks {
                curve.let_go(now, 1.0, self.rate)
            } else {
                (curve.to, curve.end.saturating_sub(now) as u32)
            })
        } else {
            None
        };
        let from = match curve.drawn {
            true => curve.next,
            false => self.paths.place(track, now),
        };
        self.curves[index] = Curve {
            off,
            before: curve.off,
            drawn: moving || there,
            from,
            next: update.map_or(from, |(place, _)| place),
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
        let before = self.solver.work;
        let solved =
            self.solver
                .least_acceleration(&self.paced, &mut self.path, &self.bounds, fixed_end);
        self.work += self.solver.work - before;
        solved.then(|| self.path[2] - stated)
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
        for index in 0..self.curves.len() {
            let id = self.paths.tracks[index].id;
            if meta.events[..others].iter().all(|event| event.id != id)
                && let Some(event) = self.told(index, sample_pos)
            {
                self.spare_events.make_room(&mut meta.events);
                meta.events.push(event);
            }
        }
    }

    /// The update of this knot for object `id`, when there is one.
    fn drawn_of(&self, id: u32) -> Option<(Place, u32)> {
        self.track(id).and_then(|index| self.curves[index].update)
    }

    /// What an update added at this knot says of the object of the track at
    /// `index`, when there is one for it.
    fn told(&self, index: usize, sample_pos: u64) -> Option<REvent> {
        let ([x, y, z, w, d, h], ramp_duration) = self.curves[index].update?;
        let id = self.paths.tracks[index].id;
        let (gain_db, _) = self.holder(id)?.gain?;
        Some(REvent {
            id,
            sample_pos,
            has_pos: true,
            pos: [x, y, z],
            gain_db,
            size: [w, d, h],
            ramp_duration,
        })
    }

    /// Put a payload in `metadata` for a knot the stream states nothing on,
    /// with the objects that have an update and no other. Returns whether there
    /// was one.
    fn insert(
        &mut self,
        metadata: &mut RVec<RMetadataFrame>,
        index: usize,
        now: u64,
        start: u64,
        ramp: u32,
    ) -> bool {
        let clock = self.bridge_clock;
        let mut events = self.spare_events.take();
        // (For all there may be another time: a list grows once.)
        events.reserve(self.curves.len());
        let date = now.wrapping_add(clock);
        events.extend((0..self.curves.len()).filter_map(|index| self.told(index, date)));
        if events.is_empty() {
            self.spare_events.keep(events);
            return false;
        }
        let meta = RMetadataFrame {
            events,
            object_channels: RVec::new(),
            channel_gains: RVec::new(),
            name_updates: RVec::new(),
            sample_pos: start.wrapping_add(clock),
            ramp_duration: ramp,
        };
        self.spare_lists.make_room(metadata);
        metadata.insert(index, meta);
        self.made.insert(index);
        true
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
        // (One without memory would take the place of one with some, and what
        // is kept has a bound.)
        if list.capacity() == 0 || list.capacity() > MAX_ROOM {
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

    /// The most there is in one.
    fn room(&self) -> usize {
        self.0.iter().map(RVec::capacity).max().unwrap_or(0)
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
