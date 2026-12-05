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
    droppable: bool,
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
                let mut state = mine.lock();
                state.failed = true;
                state.writing = false;
                state.queue.clear();
                drop(state);
                mine.changed.notify_all();
                failed(error);
            })?;
        Ok(Self { shared, capacity })
    }

    /// Queue a line. When the queue is full the oldest `droppable` line makes
    /// room, or the oldest of all.
    pub fn push(&self, bytes: Vec<u8>, droppable: bool) {
        let mut state = self.shared.lock();
        if state.failed {
            return;
        }
        if state.queue.len() >= self.capacity {
            let oldest = state.queue.iter().position(|l| l.droppable).unwrap_or(0);
            state.queue.remove(oldest);
        }
        state.queue.push_back(Line { bytes, droppable });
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
        lines.push(b"P0".to_vec(), true);
        starts.recv().unwrap();
        lines.push(b"S".to_vec(), false);
        for n in 1..=4_u8 {
            lines.push(vec![b'P', b'0' + n], true);
        }
        lines.drain(Duration::from_millis(20));
        assert!(written.lock().unwrap().is_empty());
        drop(release);
        lines.drain(Duration::from_secs(5));
        let written = written.lock().unwrap();
        assert_eq!(*written, [&b"P0"[..], b"S", b"P3", b"P4"]);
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
        lines.push(b"a".to_vec(), true);
        assert_eq!(rx.recv().unwrap(), io::ErrorKind::BrokenPipe);
        lines.push(b"b".to_vec(), false);
        lines.drain(Duration::from_secs(5));
        assert!(rx.recv().is_err());
    }
}
