//! The paths of a stream's objects as it states them: straight lines between
//! corners, for a few seconds on both sides of the block being rendered.

use bridge_api::REvent;
use std::collections::VecDeque;

/// The step a delivery payload rounds each axis of a position to: 62 across a
/// room two wide, 15 up a room one high (ETSI TS 103 420, 5.5).
pub(super) const GRID: [f64; 3] = [2.0 / 62.0, 2.0 / 62.0, 1.0 / 15.0];

/// How far off the grid a position may be and still be on it, in steps: what a
/// coordinate written to three decimals is off by.
pub(super) const ON_GRID: f64 = 0.02;

/// Corners held at most. A payload makes two, and one comes every 32 ms at
/// most in the streams this is for: 300 for the time looked at.
pub(super) const MAX_CORNERS: usize = 640;

/// A position, then a size: what one ramp takes an object to.
pub(super) type Place = [f64; 6];

/// Whether `a` and `b` are one place to the renderer, which keeps a size in
/// less than it is stated in.
pub(super) fn same_place(a: &Place, b: &Place) -> bool {
    a[..3] == b[..3] && (3..6).all(|i| a[i] as f32 == b[i] as f32)
}

/// The last ramp an object was given.
#[derive(Clone, Copy, Debug)]
struct Ramp {
    start: u64,
    end: u64,
    from: Place,
    to: Place,
}

impl Ramp {
    /// Exactly `from` and `to` at its ends.
    fn at(&self, t: u64) -> Place {
        between((self.start, &self.from), (self.end, &self.to), t)
    }
}

/// The value at `t` of the line from `a` to `b`, each one exactly at its end.
fn between(a: (u64, &Place), b: (u64, &Place), t: u64) -> Place {
    if t >= b.0 {
        return *b.1;
    }
    if t <= a.0 {
        return *a.1;
    }
    let part = (t - a.0) as f64 / (b.0 - a.0) as f64;
    std::array::from_fn(|i| a.1[i] + (b.1[i] - a.1[i]) * part)
}

/// An object at a corner.
#[derive(Clone, Copy, Debug)]
pub(super) struct Point {
    pub place: Place,
    /// One of its own ramps starts or ends here; elsewhere the corner is
    /// another object's and its path goes straight through.
    pub turn: bool,
    /// It is where its last ramp was taking it.
    pub arrived: bool,
    /// From here to the next corner, nothing may be drawn: it is silent, off
    /// the grid, moved at once, or not known.
    pub barred: bool,
}

/// One object's path.
#[derive(Debug)]
pub(super) struct Track {
    pub id: u32,
    ramp: Ramp,
    /// When it is where it is stated to be, since the stream broke off: before
    /// that, its path starts from a place that is not known, and nothing may be
    /// drawn. (See [`Paths::settled`].)
    settled: u64,
    /// Its ramp is a move at once: nothing may be drawn on it.
    at_once: bool,
    barred: bool,
    /// The stream broke off, or never stated it: its next position is where it
    /// starts, not where it goes.
    fresh: bool,
    /// One for each of [`Paths::corners`].
    pub points: VecDeque<Point>,
    /// When its last move ends.
    pub moved_until: u64,
    /// It has been below the listener's floor, so it may be again.
    pub below: bool,
}

/// The objects' paths, and the corners they share: every object's ramp starts
/// with the payload that states it, and a payload states them all.
#[derive(Debug, Default)]
pub(super) struct Paths {
    pub corners: VecDeque<u64>,
    /// Those a payload starts at.
    pub starts: VecDeque<u64>,
    pub tracks: Vec<Track>,
    /// The points of forgotten tracks, empty, for the memory: a stream that
    /// breaks off again and again has its objects followed anew each time.
    pub spare: Vec<VecDeque<Point>>,
    /// The start of the last payload.
    last: u64,
    /// Where the stream broke off, when nothing has been stated since.
    broken: Option<u64>,
    /// When an object not stated yet is settled. That is where the renderer
    /// starts anew. After anything else that is not known, never: it may be on
    /// a ramp of any length, and sent again where it is going, it keeps that
    /// one, whatever ramp is stated then. Once it is stated, being sent to
    /// another place is what gives it a ramp that is known.
    pub settled: u64,
    /// Something has been stated since the renderer started anew: until then
    /// there is no ramp to be on, whatever breaks off.
    pub stated: bool,
    /// How many points have been gone over to follow the stream, less what the
    /// audio noted since covers.
    pub work: u64,
}

impl Paths {
    /// The index of the corner at `t`, made if there is none. Making one moves
    /// no path, wherever it falls: a break may come before the last ramps.
    fn corner(&mut self, t: u64) -> usize {
        let index = self.corners.partition_point(|&at| at < t);
        if self.corners.get(index) == Some(&t) {
            return index;
        }
        // (Making room for a point is less work than working one out.)
        let moved = (self.corners.len() - index) as u64 / 8;
        self.work += self.tracks.len() as u64 * (1 + moved);
        for track in &mut self.tracks {
            let before = index.checked_sub(1).map(|at| (at, track.points[at]));
            let (place, arrived) = if t >= track.ramp.start {
                (track.ramp.at(t), t >= track.ramp.end)
            } else {
                match (before, track.points.get(index)) {
                    (Some((at, from)), Some(to)) => {
                        let from_corner = (self.corners[at], &from.place);
                        let to_corner = (self.corners[index], &to.place);
                        // The ramp it is on, if any, ends at a later corner.
                        (between(from_corner, to_corner, t), from.arrived)
                    }
                    (None, Some(first)) => (first.place, true),
                    (_, None) => (track.ramp.from, true),
                }
            };
            track.points.insert(
                index,
                Point {
                    place,
                    turn: false,
                    arrived,
                    barred: before.is_none_or(|(_, point)| point.barred),
                },
            );
        }
        self.corners.insert(index, t);
        index
    }

    /// The stream breaks off at `t`: nothing is drawn of an object from there
    /// until its place is known again. Another one starts there when `anew`, and
    /// payloads of this one that were to come later never do. Returns whether
    /// there was anything to break off since the last time.
    pub fn break_off(&mut self, t: u64, anew: bool) -> bool {
        let settled = match (anew, self.stated) {
            (true, _) => t,
            (false, true) => u64::MAX,
            (false, false) => self.settled,
        };
        if self.settled != settled {
            self.settled = settled;
            for track in &mut self.tracks {
                track.settled = settled;
            }
        }
        if anew {
            self.stated = false;
            self.last = t;
            self.starts
                .truncate(self.starts.partition_point(|&at| at < t));
            for track in &mut self.tracks {
                track.moved_until = track.moved_until.min(t);
            }
        }
        if self.tracks.is_empty() || self.broken.is_some_and(|at| at <= t) {
            return false;
        }
        let broken = self.broken.replace(t);
        // From the sample before: where an object starts again is the corner
        // at `t`, and it did not go there from where it was.
        // (Without room for that corner, or work left for it, from the one
        // before it.)
        let index = if self.corners.len() < MAX_CORNERS && !self.spent() {
            self.corner(t.saturating_sub(1))
        } else {
            let after = self.corners.partition_point(|&at| at < t);
            after.saturating_sub(1)
        };
        // It is broken off already from a later corner on.
        let until = broken.map_or(self.corners.len(), |at| {
            self.corners.partition_point(|&corner| corner < at)
        });
        if broken.is_some() && index >= until {
            return true;
        }
        self.work += self.tracks.len() as u64 * (until - index) as u64;
        for track in &mut self.tracks {
            track.fresh = true;
            track.barred = true;
            track.settled = self.settled;
            for point in track.points.range_mut(index..until) {
                point.barred = true;
            }
        }
        true
    }

    /// Whether following the stream has cost all it may for now.
    fn spent(&self) -> bool {
        self.work >= super::WORK_IN_A_ROW
    }

    /// A payload states objects, from sample `start` on, over `ramp` samples,
    /// too few to be a movement when `at_once`.
    /// Returns false when it cannot be followed, which the caller answers by
    /// breaking off there: one from before the last, or too many of them, or
    /// too much work.
    pub fn state(&mut self, start: u64, ramp: u32, at_once: bool, events: &[REvent]) -> bool {
        if start < self.last || self.corners.len() + 2 > MAX_CORNERS || self.spent() {
            return false;
        }
        self.last = start;
        self.stated = true;
        self.broken = None;
        if self.starts.back() != Some(&start) {
            self.starts.push_back(start);
        }
        // Said to take no time, a move takes a sample here.
        let end = start + u64::from(ramp.max(1));
        let first = self.corner(start);
        let last = self.corner(end);
        self.work += events.len() as u64 * (self.corners.len() - first) as u64;
        for (slot, event) in events.iter().enumerate() {
            // A payload states the same objects in the same order as the one
            // before it.
            let index = match self.tracks.get(slot) {
                Some(track) if track.id == event.id => Some(slot),
                _ => {
                    self.work += self.tracks.len() as u64 / 8;
                    self.tracks.iter().position(|track| track.id == event.id)
                }
            };
            let index = index.unwrap_or_else(|| {
                // The one with the most room: a small one would grow again.
                self.work += (self.spare.len() / 8 + self.corners.len()) as u64;
                let spare = self.spare.iter().enumerate();
                let roomiest = spare.max_by_key(|(_, points)| points.capacity());
                let roomiest = roomiest.map(|(index, _)| index);
                let points = roomiest.map_or_else(VecDeque::new, |i| self.spare.swap_remove(i));
                let settled = self.settled;
                self.tracks.push(Track::unknown(
                    event.id,
                    self.corners.len(),
                    points,
                    settled,
                ));
                self.tracks.len() - 1
            });
            self.tracks[index].state(&self.corners, first, last, at_once, event);
        }
        true
    }

    /// Forget the corners before `t`, but for the last of them.
    pub fn forget_before(&mut self, t: u64) {
        let gone = self.corners.partition_point(|&at| at < t).saturating_sub(1);
        if gone > 0 {
            self.corners.drain(..gone);
            let starts = self.starts.partition_point(|&at| at < self.corners[0]);
            self.starts.drain(..starts);
            for track in &mut self.tracks {
                track.points.drain(..gone);
            }
        }
    }

    /// Forget the objects not stated since the stream last broke off.
    pub fn forget_unstated(&mut self) {
        self.forget_tracks(|track| track.fresh);
    }

    fn forget_tracks(&mut self, gone: impl Fn(&Track) -> bool) {
        self.tracks.retain_mut(|track| {
            let gone = gone(track);
            if gone {
                track.points.clear();
                self.spare.push(std::mem::take(&mut track.points));
            }
            !gone
        });
    }

    /// Where `track` is at `t`: between two corners, or where it stands before
    /// the first and after the last.
    pub fn place(&self, track: &Track, t: u64) -> Place {
        let after = self.corners.partition_point(|&at| at < t);
        match (after.checked_sub(1), track.points.get(after)) {
            (Some(before), Some(point)) => between(
                (self.corners[before], &track.points[before].place),
                (self.corners[after], &point.place),
                t,
            ),
            (Some(before), None) => track.points[before].place,
            (None, Some(point)) => point.place,
            (None, None) => track.ramp.to,
        }
    }

    pub fn clear(&mut self) {
        self.corners.clear();
        self.starts.clear();
        self.forget_tracks(|_| true);
        self.last = 0;
        self.broken = None;
        self.settled = 0;
        self.stated = false;
        self.work = 0;
    }
}

impl Track {
    /// Its points are kept in `points`, which is empty.
    fn unknown(id: u32, corners: usize, mut points: VecDeque<Point>, settled: u64) -> Self {
        let nowhere = Point {
            place: [0.0; 6],
            turn: false,
            arrived: true,
            barred: true,
        };
        points.extend(std::iter::repeat_n(nowhere, corners));
        Self {
            id,
            ramp: Ramp {
                start: 0,
                end: 0,
                from: nowhere.place,
                to: nowhere.place,
            },
            settled,
            at_once: false,
            barred: true,
            fresh: true,
            points,
            moved_until: 0,
            below: false,
        }
    }

    /// `event` takes effect at corner `first`, with a ramp to corner `last`.
    fn state(
        &mut self,
        corners: &VecDeque<u64>,
        first: usize,
        last: usize,
        at_once: bool,
        event: &REvent,
    ) {
        if event.has_pos {
            let [x, y, z] = event.pos;
            let [w, d, h] = event.size;
            let to = [x, y, z, w, d, h];
            let known = to.iter().all(|v| v.is_finite());
            self.barred = !known
                || (0..3).any(|axis| {
                    let steps = to[axis] / GRID[axis];
                    (steps - steps.round()).abs() > ON_GRID
                });
            self.below |= z < 0.0;
            // Sent where it is going already, an object keeps its ramp
            // (`schedule::apply_move` in the renderer).
            if self.fresh || !same_place(&to, &self.ramp.to) {
                let (start, end) = (corners[first], corners[last]);
                let from = if self.fresh { to } else { self.ramp.at(start) };
                self.at_once = at_once;
                if self.fresh {
                    self.settled = self.settled.max(end);
                } else if start < self.settled {
                    self.settled = end;
                }
                if from[..3] != to[..3] {
                    self.moved_until = end;
                }
                self.ramp = Ramp {
                    start,
                    end,
                    from,
                    to,
                };
                for (point, &at) in self.points.range_mut(first..).zip(corners.range(first..)) {
                    point.place = self.ramp.at(at);
                    point.turn = at == start || at == end;
                    point.arrived = at >= end;
                }
            }
            self.fresh = false;
        }
        let barred = self.barred || self.fresh || event.gain_db == i8::MIN;
        let until = match self.at_once {
            true => self.settled.max(self.ramp.end),
            false => self.settled,
        };
        for (point, &at) in self.points.range_mut(first..).zip(corners.range(first..)) {
            point.barred = barred || at < until;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(paths: &mut Paths, at: u64, ramp: u32, x: f64) {
        let event = REvent {
            id: 7,
            sample_pos: 0,
            has_pos: true,
            pos: [x, 0.0, 0.0],
            gain_db: 0,
            size: [0.0; 3],
            ramp_duration: ramp,
        };
        assert!(paths.state(at, ramp, false, &[event]));
    }

    fn x(paths: &Paths, at: u64) -> f64 {
        paths.place(&paths.tracks[0], at)[0]
    }

    /// As the renderer has it: a new target is gone to from wherever the
    /// object is, and one it is sent to already changes nothing.
    #[test]
    fn a_path_is_the_ramps_as_the_renderer_plays_them() {
        let mut paths = Paths::default();
        state(&mut paths, 0, 100, 0.0);
        state(&mut paths, 1000, 1000, 1.0);
        state(&mut paths, 1200, 1000, 1.0);
        assert_eq!(x(&paths, 1500), 0.5);
        state(&mut paths, 1500, 1000, 0.0);
        assert_eq!(x(&paths, 1250), 0.25);
        assert_eq!(x(&paths, 2000), 0.25);
        assert_eq!(x(&paths, 9000), 0.0);
        paths.forget_before(1600);
        assert_eq!(x(&paths, 2000), 0.25);
    }

    /// After a break, an object goes to where it is stated from a place that is
    /// not known, and may take longer than stated: nothing is drawn until it
    /// has been sent to another place, and is there. Not so where the renderer
    /// starts anew: it is there when the first ramp ends.
    #[test]
    fn a_way_from_nowhere_is_barred_to_its_end() {
        let open_from = |anew: bool, forgotten: bool, places: [f64; 5]| {
            let mut paths = Paths::default();
            state(&mut paths, 0, 100, 0.0);
            state(&mut paths, 200, 5000, 3.0);
            paths.break_off(500, false);
            if anew {
                paths.break_off(550, true);
            }
            if forgotten {
                paths.forget_unstated();
            }
            for (index, place) in places.into_iter().enumerate() {
                state(&mut paths, 600 + 1000 * index as u64, 1000, place);
            }
            let points = paths.tracks[0].points.iter().zip(&paths.corners);
            let mut open = points.filter(|&(point, &at)| at >= 600 && !point.barred);
            open.next().map(|(_, &at)| at)
        };
        for forgotten in [false, true] {
            let open_from = |anew, places| open_from(anew, forgotten, places);
            assert_eq!(open_from(false, [3.0; 5]), None);
            assert_eq!(open_from(false, [3.0, 3.0, 4.0, 4.0, 5.0]), Some(3600));
            assert_eq!(open_from(false, [3.0, 4.0, 5.0, 6.0, 7.0]), Some(2600));
            assert_eq!(open_from(true, [3.0; 5]), Some(1600));
        }
        // Each time.
        let mut paths = Paths::default();
        state(&mut paths, 0, 100, 0.0);
        for index in 0..2 {
            let t = 5000 * index;
            paths.break_off(t + 500, false);
            state(&mut paths, t + 1000, 100, 3.0);
            state(&mut paths, t + 2000, 100, 4.0);
            state(&mut paths, t + 3000, 100, 4.0);
            let points = paths.tracks[0].points.iter().zip(&paths.corners);
            let mut open = points.filter(|&(point, &at)| at >= t + 500 && !point.barred);
            assert_eq!(open.next().map(|(_, &at)| at), Some(t + 2100));
        }
        // After the renderer has started anew, or at the start, only what is
        // stated, and not known, counts: before that there is no ramp to be on.
        for (started, stated) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut paths = Paths::default();
            if started {
                state(&mut paths, 0, 100, 0.0);
                paths.break_off(500, true);
            }
            paths.stated |= stated;
            paths.break_off(600, false);
            state(&mut paths, 700, 100, 3.0);
            state(&mut paths, 2000, 100, 3.0);
            let points = paths.tracks[0].points.iter().zip(&paths.corners);
            let mut open = points.filter(|&(point, &at)| at >= 700 && !point.barred);
            let open = open.next().map(|(_, &at)| at);
            assert_eq!(open, (!stated).then_some(800));
        }
        // Sent elsewhere before it is there, it is there later.
        let mut paths = Paths::default();
        state(&mut paths, 0, 1000, 3.0);
        state(&mut paths, 500, 1000, 4.0);
        state(&mut paths, 3000, 100, 5.0);
        let barred: Vec<bool> = paths.tracks[0].points.iter().map(|p| p.barred).collect();
        assert_eq!(paths.corners, [0, 500, 1000, 1500, 3000, 3100]);
        assert_eq!(barred, [true, true, true, false, false, false]);
    }

    /// Across a break there is no line, and nothing may be drawn until the
    /// object has been sent to a second place.
    #[test]
    fn no_line_crosses_a_break() {
        let mut paths = Paths::default();
        state(&mut paths, 0, 100, 0.0);
        assert!(paths.break_off(5000, false));
        assert!(!paths.break_off(6000, false), "it is broken off already");
        state(&mut paths, 8000, 100, 1.0);
        state(&mut paths, 9000, 100, 2.0);
        state(&mut paths, 9500, 100, 2.0);
        assert_eq!(x(&paths, 4999), 0.0);
        assert_eq!(x(&paths, 8000), 1.0);
        let barred: Vec<_> = paths
            .corners
            .iter()
            .zip(&paths.tracks[0].points)
            .filter(|(at, point)| **at >= 4999 && point.barred)
            .map(|(at, _)| *at)
            .collect();
        assert_eq!(barred, [4999, 8000, 8100, 9000]);
    }

    /// A payload from before the last one cannot be followed.
    #[test]
    fn a_payload_out_of_order_is_refused() {
        let mut paths = Paths::default();
        state(&mut paths, 1000, 100, 0.0);
        assert!(!paths.state(500, 100, false, &[]));
        // Broken off at one, it is at an earlier one too.
        assert!(paths.break_off(500, false));
        assert!(!paths.state(300, 100, false, &[]));
        assert!(paths.break_off(300, false));
        let barred = |at: u64| paths.tracks[0].points[paths.corners.binary_search(&at).unwrap()];
        assert!(barred(299).barred && barred(1000).barred);
    }

    /// A break before the last ramp, or inside an older one, leaves the path
    /// up to it as it was.
    #[test]
    fn a_break_in_the_past_moves_no_path() {
        for (at, anew) in [(1301, false), (1301, true), (1650, false), (500, true)] {
            let mut paths = Paths::default();
            state(&mut paths, 0, 100, 0.0);
            state(&mut paths, 1000, 1000, 1.0);
            state(&mut paths, 1600, 100, 0.0);
            let path = |paths: &Paths| -> Vec<f64> { (0..2000).map(|t| x(paths, t)).collect() };
            let before = path(&paths);
            assert!(paths.break_off(at, anew));
            for (t, (now, then)) in path(&paths).iter().zip(&before).enumerate() {
                assert!((now - then).abs() < 1e-12, "{now} for {then} at {t}");
            }
            let index = paths.corners.binary_search(&(at - 1)).unwrap();
            let track = &paths.tracks[0];
            assert_eq!(track.points[index].arrived, at == 500, "break at {at}");
            assert!(track.points.range(index..).all(|point| point.barred));
            assert_eq!(track.moved_until, if anew { at } else { 1700 });
        }
    }

    /// A payload that was to come after a new stream starts never does, and
    /// does not keep that stream's own from being followed.
    #[test]
    fn a_new_stream_starts_with_nothing_of_the_last_one() {
        let mut paths = Paths::default();
        state(&mut paths, 0, 100, 0.0);
        state(&mut paths, 9000, 100, 1.0);
        assert!(paths.break_off(5000, true));
        state(&mut paths, 5000, 100, 0.5);
        state(&mut paths, 6000, 1000, 0.0);
        assert_eq!(paths.starts, [0, 5000, 6000]);
        assert_eq!(x(&paths, 4999), 0.0);
        assert_eq!(x(&paths, 5000), 0.5);
        assert_eq!(x(&paths, 6500), 0.25);
        assert_eq!(x(&paths, 9500), 0.0);
        // One it does not state is forgotten.
        paths
            .tracks
            .push(Track::unknown(8, paths.corners.len(), VecDeque::new(), 0));
        paths.forget_unstated();
        assert_eq!(paths.tracks.len(), 1);
    }
}
