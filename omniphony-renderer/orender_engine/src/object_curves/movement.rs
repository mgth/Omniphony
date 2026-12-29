//! Which of an object's moves are one movement that the grid broke up.
//!
//! The rules are those of harlettizer's `hz_programme::curve`, which sees an
//! object's whole path. This sees a few seconds behind the block being
//! rendered and half a second ahead of it, so it can also find a movement
//! whose end is not known yet.

use super::path::{GRID, MAX_CORNERS, ON_GRID, Paths, Point, Track};

/// A hold this many times longer than the pace around it is a stop, when the
/// movement carries on the same way after it…
const PAUSE: f64 = 3.5;
/// …and when it comes back: anything that turns round is slowest there.
const PAUSE_TURNING: f64 = 6.0;
/// No hold shorter than this is a stop, in seconds…
const SHORTEST_PAUSE: f64 = 0.128;
/// …and every one longer than this is.
pub(super) const LONGEST_HOLD: f64 = 2.0;
/// A move of more steps than this, taken at once and out of proportion with
/// the moves next to it, is a jump.
const JUMP: f64 = 6.0;
/// The longest a jump takes, in seconds.
const AT_ONCE: f64 = 0.064;
/// The fewest moves, and the fewest steps from end to end, that make a
/// movement on an axis.
const LEAST_MOVES: usize = 3;
const LEAST_RANGE: f64 = 2.0;
/// A move of this many steps crossed one that was not stated on the way.
const SEVERAL: f64 = 2.0;

/// One change of place along an axis, from one stated value to the next.
#[derive(Clone, Copy, Debug)]
struct Move {
    start: f64,
    end: f64,
    /// Steps of the grid, signed.
    by: f64,
    /// It is something no movement may cross, or follows something that is.
    cut: bool,
}

impl Move {
    fn middle(&self) -> f64 {
        (self.start + self.end) / 2.0
    }
}

/// A movement under way.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Movement {
    /// How long it takes over a step, in samples.
    pub pace: f64,
    /// Where it ends, when that is known.
    pub end: Option<u64>,
}

/// Finds the movements, with working memory for as long a path as is kept: it
/// is looked for as the sound is rendered.
#[derive(Debug)]
pub(super) struct Finder {
    moves: Vec<Move>,
    paces: Vec<f64>,
    /// The jumps of the track last looked at: when each starts and ends.
    pub leaps: Vec<(u64, u64)>,
}

impl Default for Finder {
    fn default() -> Self {
        Self {
            moves: Vec::with_capacity(MAX_CORNERS),
            paces: Vec::with_capacity(MAX_CORNERS),
            leaps: Vec::with_capacity(MAX_CORNERS),
        }
    }
}

/// What is known around the block being rendered.
#[derive(Clone, Copy, Debug)]
pub(super) struct Seen {
    /// Where the movement is looked for.
    pub now: u64,
    /// The end of the audio decoded.
    pub until: u64,
    /// Samples a second.
    pub rate: f64,
}

impl Finder {
    /// Find the jumps of `track`, before its axes are looked at one by one:
    /// they are the room's and not an axis's. An object that jumps across the
    /// room while it creeps up it does not creep across the jump.
    pub fn look_at(&mut self, paths: &Paths, track: &Track, seen: Seen) {
        self.leaps.clear();
        let at_once = AT_ONCE * seen.rate;
        let steps = |a: &Point, b: &Point| {
            (0..3).fold(0.0, |most: f64, i| {
                most.max(((b.place[i] - a.place[i]) / GRID[i]).abs())
            })
        };
        // (start, end, steps) of the last two moves, the later one waiting
        // for the move after it.
        let mut before = (0, 0, 0.0);
        let mut last: Option<(u64, u64, f64)> = None;
        let mut start = None;
        for (index, b) in track.points.iter().skip(1).enumerate() {
            // One move from corner to corner of the object's own.
            let from = *start.get_or_insert(index);
            if !b.turn && index + 2 < track.points.len() {
                continue;
            }
            start = None;
            let by = steps(&track.points[from], b);
            if by == 0.0 {
                continue;
            }
            let this = (paths.corners[from], paths.corners[index + 1], by);
            if let Some(last) = last {
                self.leap(before, last, this, at_once);
                before = last;
            }
            last = Some(this);
        }
        if let Some(last) = last {
            self.leap(before, last, (u64::MAX, u64::MAX, 0.0), at_once);
        }
    }

    fn leap(
        &mut self,
        before: (u64, u64, f64),
        this: (u64, u64, f64),
        after: (u64, u64, f64),
        at_once: f64,
    ) {
        let (start, end, by) = this;
        if by <= JUMP || (end - start) as f64 > at_once {
            return;
        }
        let near = |from: u64, to: u64, by: f64| {
            if to.saturating_sub(from) as f64 <= at_once {
                by
            } else {
                0.0
            }
        };
        if by > 2.5 * near(before.1, start, before.2).max(near(end, after.0, after.2)) {
            self.leaps.push((start, end));
        }
    }

    /// The movement `track`, last [looked at](Self::look_at), is in the middle
    /// of on `axis`.
    pub fn movement(
        &mut self,
        paths: &Paths,
        track: &Track,
        axis: usize,
        seen: Seen,
    ) -> Option<Movement> {
        let bar = self.collect(paths, track, axis);
        let now = seen.now as f64;
        let shortest = SHORTEST_PAUSE * seen.rate;
        let mut from = 0;
        for to in 0..self.moves.len() {
            let next = self.moves.get(to + 1);
            if next.is_some() && !self.parted(to, seen.rate) {
                continue;
            }
            let first = std::mem::replace(&mut from, to + 1);
            let run = &self.moves[first..=to];
            let last = run[run.len() - 1];
            if !is_movement(run) {
                continue;
            }
            // It was under way before its first move, by the half step it
            // takes to change a code, and after its last. But never over more
            // than half the hold there, which the movement on the other side
            // of it may want as well.
            let mut start = (run[0].middle() - self.paces[first] / 2.0).min(run[0].start);
            if run[0].cut {
                start = run[0].start;
            } else if let Some(before) = first.checked_sub(1).map(|i| self.moves[i]) {
                start = start.max((before.end + run[0].start) / 2.0);
            }
            if start > now {
                return None;
            }
            let tail = self.paces[to - 1];
            let mut end = (last.middle() + tail / 2.0).max(last.end);
            if let Some(next) = next {
                end = end.min((last.end + next.start) / 2.0);
            }
            // With nothing after it, it goes on until it has stood still for
            // too long.
            let slowest = self.paces[to.saturating_sub(2).max(first)..to]
                .iter()
                .fold(0.0, |slowest: f64, &pace| slowest.max(pace));
            let still = seen.until as f64 - last.end;
            let over = next.is_some()
                || bar.is_some()
                || (still > shortest && still > PAUSE * slowest)
                || self.stopped_short(&last, still, shortest);
            if let Some(bar) = bar {
                end = end.min(bar.max(last.end));
            }
            if over && end <= now {
                continue;
            }
            let steps: f64 = run.iter().map(|m| m.by.abs()).sum();
            return Some(Movement {
                pace: ((end - start) / steps).max(1.0),
                end: over.then_some(end as u64),
            });
        }
        None
    }

    /// The moves of `track` on `axis`, and the paces between them: how long
    /// each gap took over a step, from the middle of one move to the middle of
    /// the next, shared out between the steps they made. Returns where the
    /// object is next barred after its last move.
    fn collect(&mut self, paths: &Paths, track: &Track, axis: usize) -> Option<f64> {
        self.moves.clear();
        let mut barred = true;
        let mut bar = None;
        // The last move had not got where it was sent when something else took
        // over: what follows the same way carries it on.
        let mut under_way = false;
        // (The leaps come in order, like the corners.)
        let mut leap = 0;
        for (index, (a, b)) in track
            .points
            .iter()
            .zip(track.points.iter().skip(1))
            .enumerate()
        {
            let (start, end) = (paths.corners[index], paths.corners[index + 1]);
            if a.barred {
                barred = true;
                bar.get_or_insert(start as f64);
            }
            if a.place[axis] == b.place[axis] {
                under_way = false;
                continue;
            }
            let by = (b.place[axis] - a.place[axis]) / GRID[axis];
            while self.leaps.get(leap).is_some_and(|l| l.1 <= start) {
                leap += 1;
            }
            let leaps = self.leaps.get(leap).is_some_and(|l| l.0 < end);
            let cut = barred || leaps;
            match self.moves.last_mut() {
                Some(last) if under_way && !cut && last.by * by > 0.0 => {
                    last.end = end as f64;
                    last.by += by;
                }
                _ => self.moves.push(Move {
                    start: start as f64,
                    end: end as f64,
                    by,
                    cut,
                }),
            }
            // A jump is on neither side's movement; nor is what is barred.
            barred = leaps || a.barred;
            bar = (leaps || a.barred).then_some(start as f64);
            under_way = !b.arrived;
        }
        if track.points.back().is_some_and(|point| point.barred) {
            bar.get_or_insert(paths.corners[paths.corners.len() - 1] as f64);
        }
        self.paces.clear();
        self.paces.extend(self.moves.windows(2).map(|w| {
            let steps = ((w[0].by.abs() + w[1].by.abs()) / 2.0).max(1.0);
            (w[1].middle() - w[0].middle()) / steps
        }));
        bar
    }

    /// Whether the object did something else between move `index` and the
    /// next.
    fn parted(&self, index: usize, rate: f64) -> bool {
        let barred = |i: usize| {
            self.moves[i + 1].cut
                || self.moves[i + 1].start - self.moves[i].end > LONGEST_HOLD * rate
        };
        if barred(index) {
            return true;
        }
        let (a, b) = (&self.moves[index], &self.moves[index + 1]);
        let hold = b.start - a.end;
        let shortest = SHORTEST_PAUSE * rate;
        if hold <= shortest {
            return false;
        }
        if self.stopped_short(a, hold, shortest) || self.stopped_short(b, hold, shortest) {
            return true;
        }
        let around = (index.saturating_sub(2)..index)
            .rev()
            .take_while(|&i| !barred(i))
            .chain((index + 1..(index + 3).min(self.paces.len())).take_while(|&i| !barred(i)))
            .map(|i| self.paces[i])
            .fold(0.0, f64::max);
        let times = if a.by * b.by < 0.0 {
            PAUSE_TURNING
        } else {
            PAUSE
        };
        around > 0.0 && hold > times * around
    }

    /// Whether a hold of `hold` samples next to `this` is one the object made,
    /// and not the grid: a move of one step says nothing of how fast the
    /// object went, but one of several does, and at that speed the next code
    /// would have changed long before.
    fn stopped_short(&self, this: &Move, hold: f64, shortest: f64) -> bool {
        let steps = this.by.abs();
        steps >= SEVERAL - 2.0 * ON_GRID
            && hold > shortest
            && hold > PAUSE * (this.end - this.start) / steps
    }
}

fn is_movement(run: &[Move]) -> bool {
    let (mut at, mut low, mut high) = (0.0f64, 0.0f64, 0.0f64);
    for m in run {
        at += m.by;
        low = low.min(at);
        high = high.max(at);
    }
    // Both ends of the range are stated, each as near the grid as that.
    run.len() >= LEAST_MOVES && high - low >= LEAST_RANGE - 2.0 * ON_GRID
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge_api::REvent;

    const RATE: f64 = 48_000.0;
    const BLOCK: u64 = 1536;

    /// An object that goes to `codes` on the first axis, one a block, stated
    /// when it changes, and the movement it is in at block `now`.
    fn movement(codes: &[i32], now: u64) -> Option<Movement> {
        let mut paths = Paths::default();
        for (block, code) in codes.iter().enumerate() {
            if block > 0 && codes[block - 1] == *code {
                continue;
            }
            let event = REvent {
                id: 0,
                sample_pos: 0,
                has_pos: true,
                pos: [f64::from(*code) * GRID[0], 0.0, 0.0],
                gain_db: 0,
                size: [0.0; 3],
                ramp_duration: BLOCK as u32,
            };
            assert!(paths.state(block as u64 * BLOCK, BLOCK as u32, false, &[event]));
        }
        let seen = Seen {
            now: now * BLOCK,
            until: codes.len() as u64 * BLOCK,
            rate: RATE,
        };
        let mut finder = Finder::default();
        finder.look_at(&paths, &paths.tracks[0], seen);
        finder.movement(&paths, &paths.tracks[0], 0, seen)
    }

    /// `steps` codes, each held `hold` blocks.
    fn walk(steps: i32, by: i32, hold: usize) -> Vec<i32> {
        (0..steps)
            .flat_map(|step| std::iter::repeat_n(step * by, hold))
            .collect()
    }

    #[test]
    fn a_walk_is_a_movement_at_its_pace() {
        let found = movement(&walk(10, 1, 6), 30).unwrap();
        let blocks = found.pace / BLOCK as f64;
        assert!((5.0..7.0).contains(&blocks), "{blocks} blocks a step");
        assert_eq!(found.end, None, "nothing says that it stops");
    }

    #[test]
    fn a_walk_ends_where_it_stands_still() {
        let mut codes = walk(10, 1, 6);
        let last = codes[codes.len() - 1];
        codes.extend([last; 40]);
        let end = movement(&codes, 30).unwrap().end.unwrap();
        // The last code is reached a block after it is sent, on block 54, and
        // the object is said to go on by half of what a step takes it.
        assert!((55 * BLOCK..=58 * BLOCK).contains(&end), "{}", end / BLOCK);
        assert_eq!(movement(&codes, 80), None);
    }

    #[test]
    fn what_is_no_movement_is_not_found() {
        let tremble: Vec<i32> = (0..60).map(|block| block / 6 % 2).collect();
        assert_eq!(movement(&tremble, 30), None, "between two codes");
        assert_eq!(movement(&walk(10, 3, 12), 60), None, "from stop to stop");
        assert_eq!(movement(&walk(10, 20, 12), 60), None, "in jumps");
        assert_eq!(movement(&walk(2, 1, 30), 30), None, "one step");
    }
}
