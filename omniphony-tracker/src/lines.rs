//! Lines written by a thread of their own: a reader that pauses (a full pipe)
//! must not hold up the source, which may have a link to release.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// A bounded queue of lines and the thread that writes them.
#[derive(Clone)]
pub struct Lines {
    shared: Arc<Shared>,
    capacity: usize,
}

struct Shared {
    state: Mutex<State>,
    /// A line was queued, or every line is written.
    changed: Condvar,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Line>,
    /// The thread holds a line not written yet.
    writing: bool,
    /// Writing failed: what follows is discarded.
    failed: bool,
}

struct Line {
    bytes: Vec<u8>,
    kind: Kind,
}

/// What a line is to the queue when it is full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// One of a stream of samples: the oldest makes room first.
    Sample,
    /// A state that the next one replaces: only the last queued matters to
    /// the reader, once every sample is gone.
    State,
    /// A state that also separates the samples before it from those after
    /// (`stale`): the reader must see one between the two, whatever else
    /// is dropped.
    Boundary,
}

/// Which line of a full queue makes room. The oldest sample, if there is
/// one: the states around it stay, boundaries included. A queue of states
/// only (the reader paused while the state kept changing): the oldest state
/// that is neither the last (the current one) nor a boundary; then the
/// oldest boundary that another follows, with no sample between them to
/// separate. What is left is at most one boundary and the current state, so
/// a queue of three lines or more always has room for both and a sample.
fn evicted(queue: &VecDeque<Line>) -> usize {
    if let Some(sample) = queue.iter().position(|l| l.kind == Kind::Sample) {
        return sample;
    }
    let last = queue.len().saturating_sub(1);
    if let Some(state) = queue.iter().take(last).position(|l| l.kind == Kind::State) {
        return state;
    }
    let boundaries = || {
        queue
            .iter()
            .enumerate()
            .filter(|(_, l)| l.kind == Kind::Boundary)
    };
    if boundaries().count() > 1 {
        return boundaries().next().map_or(0, |(index, _)| index);
    }
    // One boundary and the current state fill the queue (a capacity of two):
    // the state goes, the boundary stays.
    queue
        .iter()
        .position(|l| l.kind != Kind::Boundary)
        .unwrap_or(0)
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Lines {
    /// Start the thread `name`, which hands each line to `write`, until it
    /// fails: `failed` is then called, once.
    pub fn spawn(
        name: &str,
        capacity: usize,
        mut write: impl FnMut(&[u8]) -> io::Result<()> + Send + 'static,
        failed: impl FnOnce(io::Error) + Send + 'static,
    ) -> io::Result<Self> {
        // A boundary, the current state and a sample: with less room one of
        // the three would have to go ([`evicted`]).
        assert!(capacity >= 3, "a queue of {capacity} lines is too short");
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let mine = Arc::clone(&shared);
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let error = loop {
                    let line = {
                        let mut state = mine.lock();
                        state.writing = false;
                        loop {
                            if let Some(line) = state.queue.pop_front() {
                                state.writing = true;
                                break line;
                            }
                            mine.changed.notify_all();
                            state = mine.changed.wait(state).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    if let Err(e) = write(&line.bytes) {
                        break e;
                    }
                };
                // Reported before anyone waiting in `drain` is let go: what
                // the report records (the exit code) is then already there
                // for whoever drained to read.
                failed(error);
                let mut state = mine.lock();
                state.failed = true;
                state.writing = false;
                state.queue.clear();
                drop(state);
                mine.changed.notify_all();
            })?;
        Ok(Self { shared, capacity })
    }

    /// Queue a line. When the queue is full one line makes room
    /// ([`evicted`]): never the boundary between two streams of samples.
    pub fn push(&self, bytes: Vec<u8>, kind: Kind) {
        let mut state = self.shared.lock();
        if state.failed {
            return;
        }
        if state.queue.len() >= self.capacity {
            let index = evicted(&state.queue);
            state.queue.remove(index);
        }
        state.queue.push_back(Line { bytes, kind });
        drop(state);
        self.shared.changed.notify_all();
    }

    /// Wait until every line is written, at most `limit`.
    pub fn drain(&self, limit: Duration) {
        let pending = |s: &mut State| s.writing || !s.queue.is_empty();
        let state = self.shared.lock();
        let _ = self
            .shared
            .changed
            .wait_timeout_while(state, limit, pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocked_write_holds_up_nobody_and_keeps_the_newest() {
        let (started, starts) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&written);
        let lines = Lines::spawn(
            "test",
            3,
            move |line| {
                let _ = started.send(());
                let _ = gate.recv();
                sink.lock().unwrap().push(line.to_vec());
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        lines.push(b"P0".to_vec(), Kind::Sample);
        starts.recv().unwrap();
        lines.push(b"S".to_vec(), Kind::State);
        for n in 1..=4_u8 {
            lines.push(vec![b'P', b'0' + n], Kind::Sample);
        }
        lines.drain(Duration::from_millis(20));
        assert!(written.lock().unwrap().is_empty());
        drop(release);
        lines.drain(Duration::from_secs(5));
        let written = written.lock().unwrap();
        assert_eq!(*written, [&b"P0"[..], b"S", b"P3", b"P4"]);
    }

    /// The reader pauses, the stream goes stale and resumes under names that
    /// keep changing: however full the queue gets, a boundary stays between
    /// the poses written before and the first pose kept of the new stream,
    /// and the last state is the current one.
    #[test]
    fn a_full_queue_keeps_the_boundary_between_two_streams() {
        fn line(text: &str, kind: Kind) -> Line {
            Line {
                bytes: text.as_bytes().to_vec(),
                kind,
            }
        }
        fn push(queue: &mut VecDeque<Line>, capacity: usize, text: &str, kind: Kind) {
            if queue.len() >= capacity {
                let index = evicted(queue);
                queue.remove(index);
            }
            queue.push_back(line(text, kind));
        }
        fn texts(queue: &VecDeque<Line>) -> Vec<String> {
            queue
                .iter()
                .map(|l| String::from_utf8(l.bytes.clone()).unwrap())
                .collect()
        }
        for capacity in [3, 4, 8, 32] {
            // Old poses, then the silence, then a new stream whose name
            // alternates with each pose.
            let mut queue = VecDeque::new();
            for n in 0..capacity {
                push(&mut queue, capacity, &format!("old{n}"), Kind::Sample);
            }
            push(&mut queue, capacity, "stale", Kind::Boundary);
            for n in 0..200 {
                push(&mut queue, capacity, &format!("name{n}"), Kind::State);
                push(&mut queue, capacity, &format!("new{n}"), Kind::Sample);
            }
            let kept = texts(&queue);
            let stale = kept.iter().position(|t| t == "stale");
            let first_new = kept.iter().position(|t| t.starts_with("new"));
            assert!(stale.is_some(), "{capacity}: {kept:?}");
            assert!(
                stale < first_new || first_new.is_none(),
                "{capacity}: {kept:?}"
            );
            assert!(!kept.iter().any(|t| t.starts_with("old")), "{kept:?}");
            assert_eq!(kept.last().map(String::as_str), Some("new199"));
            assert!(kept.contains(&"name199".to_owned()), "{capacity}: {kept:?}");

            // States only: one boundary and the current state are what is
            // left, the later boundary when there are several.
            let mut queue = VecDeque::new();
            for n in 0..100 {
                push(&mut queue, capacity, &format!("stale{n}"), Kind::Boundary);
                push(&mut queue, capacity, &format!("name{n}"), Kind::State);
            }
            let kept = texts(&queue);
            assert!(kept.contains(&"stale99".to_owned()), "{capacity}: {kept:?}");
            assert_eq!(kept.last().map(String::as_str), Some("name99"));
        }
    }

    #[test]
    fn a_failed_write_is_reported_once_and_drains() {
        let (tx, rx) = std::sync::mpsc::channel();
        let lines = Lines::spawn(
            "test",
            3,
            |_| Err(io::ErrorKind::BrokenPipe.into()),
            move |e| tx.send(e.kind()).unwrap(),
        )
        .unwrap();
        lines.push(b"a".to_vec(), Kind::Sample);
        assert_eq!(rx.recv().unwrap(), io::ErrorKind::BrokenPipe);
        lines.push(b"b".to_vec(), Kind::State);
        lines.drain(Duration::from_secs(5));
        assert!(rx.recv().is_err());
    }
}
