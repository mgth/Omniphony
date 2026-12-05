//! The HRTF (SOFA) upload a client sends in chunks: `begin [s name, i
//! total_bytes]` → `chunk [i seq, b data]`* → `end [i chunks]`.
//!
//! One transfer at a time, held by the listener thread and owned by the peer
//! that began it. The invariant: **a transfer that will never finish holds no
//! memory, and is never activated.** A transfer ends in exactly one of these
//! ways, each of which frees its buffer:
//!
//! - its owner's `end` matches what was received: the file is handed back to
//!   be written and selected ([`End::Complete`]);
//! - its owner's `end` does not match, one of its chunks is out of sequence or
//!   overruns the announced size, or its owner begins again (a valid `begin`
//!   replaces it, a refused one drops it);
//! - another peer begins a transfer: the newer one wins;
//! - nothing of it was accepted for [`IDLE_TIMEOUT`], or its owner's stream
//!   connection closed ([`HrtfUpload::expire`], run by the listener when its
//!   queue is empty);
//! - the listener ends (the slot is the listener thread's, dropped with it).
//!
//! Only the owner's messages touch a transfer: a chunk or an `end` from anyone
//! else — a client whose own transfer expired or was replaced — is ignored, so
//! the end of an older transfer never disturbs a newer one.
//!
//! The buffer follows what was received, not what `begin` announced: a `begin`
//! reserves nothing.

use std::time::{Duration, Instant};

/// Cap on an uploaded HRTF file: 1 GiB.
pub(crate) const MAX_BYTES: usize = 1 << 30;

/// How long a transfer may go without an accepted chunk before it is dropped.
/// Three times what the Studio waits for room in its send window before it
/// gives an upload up (10 s), so a slow but live upload is never cut.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

struct Transfer<O> {
    owner: O,
    name: String,
    total: usize,
    data: Vec<u8>,
    chunks: u32,
    /// When `begin` or the last chunk was accepted.
    last_activity: Instant,
}

/// The upload slot. `O` identifies a sender (the engine's `Peer`).
pub(crate) struct HrtfUpload<O> {
    open: Option<Transfer<O>>,
}

impl<O> Default for HrtfUpload<O> {
    fn default() -> Self {
        Self { open: None }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Begin {
    /// A transfer is open for `name`. `replaced` names the file of the
    /// transfer it took the slot from, whoever owned it.
    Started {
        name: String,
        total: usize,
        replaced: Option<String>,
    },
    /// Refused. The sender's own open transfer, if any, was dropped
    /// (`dropped_own`); another peer's is left alone.
    BadName {
        dropped_own: bool,
    },
    BadSize {
        dropped_own: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Chunk {
    Accepted,
    /// No transfer is open, or the open one is another peer's: ignored.
    Ignored,
    /// Out of sequence or past the announced size: the transfer is dropped.
    Aborted,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// Everything announced was received: the file, to write and select.
    Complete { name: String, data: Vec<u8> },
    /// The owner ended a transfer that is not whole: dropped.
    Incomplete {
        received: usize,
        total: usize,
        chunks: u32,
        expected_chunks: u32,
    },
    /// No transfer is open, or the open one is another peer's: ignored.
    Ignored,
}

/// Why [`HrtfUpload::expire`] dropped a transfer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Expiry {
    Idle,
    OwnerGone,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Expired {
    pub(crate) name: String,
    pub(crate) received: usize,
    pub(crate) total: usize,
    pub(crate) why: Expiry,
}

/// The file name of an upload: the last path component, a `.sofa`.
fn file_name(name: &str) -> Option<String> {
    let base = std::path::Path::new(name)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    base.to_ascii_lowercase().ends_with(".sofa").then_some(base)
}

impl<O: PartialEq> HrtfUpload<O> {
    fn owned_by(&self, sender: &O) -> bool {
        self.open.as_ref().is_some_and(|up| up.owner == *sender)
    }

    /// Drop the open transfer if it is `sender`'s.
    fn drop_own(&mut self, sender: &O) -> bool {
        let own = self.owned_by(sender);
        if own {
            self.open = None;
        }
        own
    }

    pub(crate) fn begin(&mut self, sender: O, name: &str, total: i64, now: Instant) -> Begin {
        let Some(name) = file_name(name) else {
            return Begin::BadName {
                dropped_own: self.drop_own(&sender),
            };
        };
        let total = match usize::try_from(total) {
            Ok(total) if total > 0 && total <= MAX_BYTES => total,
            _ => {
                return Begin::BadSize {
                    dropped_own: self.drop_own(&sender),
                };
            }
        };
        let replaced = self.open.take().map(|up| up.name);
        self.open = Some(Transfer {
            owner: sender,
            name: name.clone(),
            total,
            // Nothing reserved: the buffer grows with the chunks.
            data: Vec::new(),
            chunks: 0,
            last_activity: now,
        });
        Begin::Started {
            name,
            total,
            replaced,
        }
    }

    pub(crate) fn chunk(&mut self, sender: &O, seq: u32, data: &[u8], now: Instant) -> Chunk {
        let Some(up) = self.open.as_mut().filter(|up| up.owner == *sender) else {
            return Chunk::Ignored;
        };
        if seq != up.chunks || data.len() > up.total - up.data.len() {
            self.open = None;
            return Chunk::Aborted;
        }
        let spare = up.data.capacity() - up.data.len();
        if spare < data.len() {
            // Double, like `Vec` would, but never past what was announced.
            let remaining = up.total - up.data.len();
            let grow = data.len().max(up.data.len()).min(remaining);
            up.data.reserve_exact(grow);
        }
        up.data.extend_from_slice(data);
        up.chunks += 1;
        up.last_activity = now;
        Chunk::Accepted
    }

    pub(crate) fn end(&mut self, sender: &O, chunks: u32) -> End {
        if !self.owned_by(sender) {
            return End::Ignored;
        }
        let Some(up) = self.open.take() else {
            return End::Ignored;
        };
        if up.chunks == chunks && up.data.len() == up.total {
            End::Complete {
                name: up.name,
                data: up.data,
            }
        } else {
            End::Incomplete {
                received: up.data.len(),
                total: up.total,
                chunks: up.chunks,
                expected_chunks: chunks,
            }
        }
    }

    /// Drop the open transfer when nothing of it was accepted for
    /// [`IDLE_TIMEOUT`], or when `gone` says its owner is (a closed stream
    /// connection). The listener calls this when its queue is empty, so a
    /// chunk that waited behind a slow message is taken before the clock is
    /// read.
    pub(crate) fn expire(&mut self, now: Instant, gone: impl Fn(&O) -> bool) -> Option<Expired> {
        let up = self.open.as_ref()?;
        let why = if gone(&up.owner) {
            Expiry::OwnerGone
        } else if now.saturating_duration_since(up.last_activity) >= IDLE_TIMEOUT {
            Expiry::Idle
        } else {
            return None;
        };
        let up = self.open.take()?;
        Some(Expired {
            name: up.name,
            received: up.data.len(),
            total: up.total,
            why,
        })
    }

    /// Bytes the slot holds for the open transfer (its buffer's capacity).
    #[cfg(test)]
    pub(crate) fn held_bytes(&self) -> usize {
        self.open.as_ref().map_or(0, |up| up.data.capacity())
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self) -> bool {
        self.open.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u32 = 1;
    const B: u32 = 2;

    fn nobody_gone(_: &u32) -> bool {
        false
    }

    fn started(name: &str, total: usize, replaced: Option<&str>) -> Begin {
        Begin::Started {
            name: name.to_string(),
            total,
            replaced: replaced.map(str::to_string),
        }
    }

    /// A slot with `sender`'s transfer of `total` bytes open and `chunks`
    /// 4-byte chunks received.
    fn open(sender: u32, total: usize, chunks: u32, now: Instant) -> HrtfUpload<u32> {
        let mut slot = HrtfUpload::default();
        assert_eq!(
            slot.begin(sender, "a.sofa", total as i64, now),
            started("a.sofa", total, None)
        );
        for seq in 0..chunks {
            assert_eq!(
                slot.chunk(&sender, seq, &[seq as u8; 4], now),
                Chunk::Accepted
            );
        }
        slot
    }

    #[test]
    fn a_whole_transfer_completes_with_its_bytes() {
        let now = Instant::now();
        let mut slot = HrtfUpload::default();
        slot.begin(A, "/some/dir/Set.SOFA", 6, now);
        assert_eq!(slot.chunk(&A, 0, b"abcd", now), Chunk::Accepted);
        assert_eq!(slot.chunk(&A, 1, b"ef", now), Chunk::Accepted);
        assert_eq!(
            slot.end(&A, 2),
            End::Complete {
                name: "Set.SOFA".to_string(),
                data: b"abcdef".to_vec(),
            }
        );
        assert!(!slot.is_open());
    }

    /// `begin` reserves nothing, whatever it announces; the buffer follows the
    /// chunks and never passes the announced size.
    #[test]
    fn the_buffer_follows_the_chunks_not_the_announced_size() {
        let now = Instant::now();
        let mut slot = HrtfUpload::default();
        slot.begin(A, "a.sofa", MAX_BYTES as i64, now);
        assert_eq!(slot.held_bytes(), 0);
        slot.chunk(&A, 0, &[0; 1000], now);
        assert_eq!(slot.held_bytes(), 1000);
        slot.chunk(&A, 1, &[0; 1000], now);
        slot.chunk(&A, 2, &[0; 1000], now);
        assert!(slot.held_bytes() <= 4000, "{}", slot.held_bytes());

        let mut slot = HrtfUpload::default();
        slot.begin(A, "a.sofa", 2500, now);
        for seq in 0..2 {
            slot.chunk(&A, seq, &[0; 1000], now);
        }
        assert_eq!(slot.chunk(&A, 2, &[0; 500], now), Chunk::Accepted);
        assert_eq!(slot.held_bytes(), 2500);
    }

    #[test]
    fn a_begin_with_a_bad_name_or_size_opens_nothing() {
        let now = Instant::now();
        let mut slot = HrtfUpload::<u32>::default();
        for name in ["", "a.txt", "dir/", ".."] {
            assert_eq!(
                slot.begin(A, name, 8, now),
                Begin::BadName { dropped_own: false },
                "{name:?}"
            );
        }
        for total in [0, -1, MAX_BYTES as i64 + 1, i64::MAX] {
            assert_eq!(
                slot.begin(A, "a.sofa", total, now),
                Begin::BadSize { dropped_own: false },
                "{total}"
            );
        }
        assert!(!slot.is_open());
    }

    /// Cancelled right after `begin`: nothing else ever comes.
    #[test]
    fn a_transfer_abandoned_after_begin_expires() {
        let t0 = Instant::now();
        let mut slot = open(A, 8, 0, t0);
        assert_eq!(
            slot.expire(t0 + IDLE_TIMEOUT - Duration::from_millis(1), nobody_gone),
            None
        );
        assert!(slot.is_open());
        assert_eq!(
            slot.expire(t0 + IDLE_TIMEOUT, nobody_gone),
            Some(Expired {
                name: "a.sofa".to_string(),
                received: 0,
                total: 8,
                why: Expiry::Idle,
            })
        );
        assert!(!slot.is_open());
        assert_eq!(slot.held_bytes(), 0);
    }

    /// Cancelled after some chunks: the clock runs from the last one accepted.
    #[test]
    fn a_transfer_abandoned_after_some_chunks_expires() {
        let t0 = Instant::now();
        let mut slot = open(A, 12, 1, t0);
        let t1 = t0 + Duration::from_secs(20);
        assert_eq!(slot.chunk(&A, 1, &[1; 4], t1), Chunk::Accepted);
        assert_eq!(slot.expire(t0 + IDLE_TIMEOUT, nobody_gone), None);
        let expired = slot.expire(t1 + IDLE_TIMEOUT, nobody_gone).unwrap();
        assert_eq!((expired.received, expired.why), (8, Expiry::Idle));
        assert!(!slot.is_open());
    }

    /// Every chunk arrived but the `end` never did (the sender refused to
    /// send it, or stopped): the whole file is dropped, not activated.
    #[test]
    fn a_whole_transfer_without_its_end_expires() {
        let t0 = Instant::now();
        let mut slot = open(A, 8, 2, t0);
        let expired = slot.expire(t0 + IDLE_TIMEOUT, nobody_gone).unwrap();
        assert_eq!((expired.received, expired.total), (8, 8));
        assert_eq!(slot.end(&A, 2), End::Ignored);
    }

    /// A slow upload is not an abandoned one: each accepted chunk restarts
    /// the clock, however long the whole takes.
    #[test]
    fn a_slow_transfer_is_not_expired() {
        let t0 = Instant::now();
        let step = IDLE_TIMEOUT - Duration::from_secs(1);
        let mut slot = open(A, 40, 0, t0);
        for seq in 0..10u32 {
            let now = t0 + step * (seq + 1);
            assert_eq!(slot.expire(now, nobody_gone), None);
            assert_eq!(slot.chunk(&A, seq, &[0; 4], now), Chunk::Accepted);
        }
        assert!(matches!(slot.end(&A, 10), End::Complete { .. }));
    }

    /// The owner's stream connection closed: dropped at once, not after the
    /// idle time.
    #[test]
    fn a_transfer_whose_owner_is_gone_is_dropped_at_once() {
        let t0 = Instant::now();
        let mut slot = open(A, 12, 2, t0);
        assert_eq!(slot.expire(t0, |owner| *owner == B), None);
        let expired = slot.expire(t0, |owner| *owner == A).unwrap();
        assert_eq!(expired.why, Expiry::OwnerGone);
        assert!(!slot.is_open());
    }

    #[test]
    fn a_chunk_or_an_end_for_an_expired_transfer_is_ignored() {
        let t0 = Instant::now();
        let mut slot = open(A, 12, 2, t0);
        slot.expire(t0 + IDLE_TIMEOUT, nobody_gone).unwrap();
        assert_eq!(
            slot.chunk(&A, 2, &[2; 4], t0 + IDLE_TIMEOUT),
            Chunk::Ignored
        );
        assert_eq!(slot.end(&A, 3), End::Ignored);
        assert!(!slot.is_open());
        assert_eq!(slot.held_bytes(), 0);
    }

    /// An `end` that does not match what was received is how a sender gives
    /// a transfer up: dropped, never activated, even with every byte there.
    #[test]
    fn a_mismatched_end_drops_the_transfer() {
        let now = Instant::now();
        let mut slot = open(A, 12, 2, now);
        assert_eq!(
            slot.end(&A, 2),
            End::Incomplete {
                received: 8,
                total: 12,
                chunks: 2,
                expected_chunks: 2,
            }
        );
        assert!(!slot.is_open());

        let mut slot = open(A, 8, 2, now);
        assert!(matches!(
            slot.end(&A, 0),
            End::Incomplete { received: 8, .. }
        ));
        assert!(!slot.is_open());
        assert_eq!(slot.end(&A, 2), End::Ignored);
    }

    #[test]
    fn an_out_of_sequence_or_oversize_chunk_drops_the_transfer() {
        let now = Instant::now();
        let mut slot = open(A, 12, 1, now);
        assert_eq!(slot.chunk(&A, 2, &[0; 4], now), Chunk::Aborted);
        assert!(!slot.is_open());
        assert_eq!(slot.chunk(&A, 1, &[0; 4], now), Chunk::Ignored);

        let mut slot = open(A, 6, 1, now);
        assert_eq!(slot.chunk(&A, 1, &[0; 4], now), Chunk::Aborted);
        assert!(!slot.is_open());
    }

    /// A second `begin` from the same client replaces the open transfer, and
    /// the new one starts empty at chunk 0.
    #[test]
    fn a_second_begin_from_the_owner_replaces_its_transfer() {
        let now = Instant::now();
        let mut slot = open(A, 12, 2, now);
        assert_eq!(
            slot.begin(A, "b.sofa", 4, now),
            started("b.sofa", 4, Some("a.sofa"))
        );
        assert_eq!(slot.held_bytes(), 0);
        // A chunk of the replaced transfer that was still on its way cannot
        // be told from a bad chunk of the new one: the new one is dropped
        // rather than filled with it.
        assert_eq!(slot.chunk(&A, 2, &[2; 4], now), Chunk::Aborted);

        let mut slot = open(A, 12, 2, now);
        slot.begin(A, "b.sofa", 4, now);
        assert_eq!(slot.chunk(&A, 0, b"wxyz", now), Chunk::Accepted);
        assert_eq!(
            slot.end(&A, 1),
            End::Complete {
                name: "b.sofa".to_string(),
                data: b"wxyz".to_vec(),
            }
        );
    }

    /// A refused `begin` drops its sender's own transfer (it meant to start
    /// over) and leaves another client's alone.
    #[test]
    fn a_refused_begin_drops_only_its_senders_transfer() {
        let now = Instant::now();
        let mut slot = open(A, 12, 2, now);
        assert_eq!(
            slot.begin(B, "b.txt", 4, now),
            Begin::BadName { dropped_own: false }
        );
        assert_eq!(
            slot.begin(B, "b.sofa", 0, now),
            Begin::BadSize { dropped_own: false }
        );
        assert_eq!(slot.chunk(&A, 2, &[2; 4], now), Chunk::Accepted);

        assert_eq!(
            slot.begin(A, "a.sofa", 0, now),
            Begin::BadSize { dropped_own: true }
        );
        assert!(!slot.is_open());
        let mut slot = open(A, 12, 2, now);
        assert_eq!(
            slot.begin(A, "a.txt", 4, now),
            Begin::BadName { dropped_own: true }
        );
        assert!(!slot.is_open());
    }

    /// The newer transfer wins the slot, and nothing the older one's client
    /// still sends — chunks in sequence or not, an `end`, matching or not —
    /// reaches it.
    #[test]
    fn what_is_left_of_an_older_transfer_does_not_disturb_a_newer_one() {
        let now = Instant::now();
        let mut slot = open(A, 12, 1, now);
        assert_eq!(
            slot.begin(B, "b.sofa", 8, now),
            started("b.sofa", 8, Some("a.sofa"))
        );
        assert_eq!(slot.chunk(&B, 0, b"0123", now), Chunk::Accepted);

        assert_eq!(slot.chunk(&A, 1, b"AAAA", now), Chunk::Ignored);
        assert_eq!(slot.chunk(&A, 7, b"AAAA", now), Chunk::Ignored);
        assert_eq!(slot.chunk(&A, 1, &[0; 64], now), Chunk::Ignored);
        assert_eq!(slot.end(&A, 1), End::Ignored);
        assert_eq!(slot.end(&A, 0), End::Ignored);

        assert_eq!(slot.chunk(&B, 1, b"4567", now), Chunk::Accepted);
        assert_eq!(
            slot.end(&B, 2),
            End::Complete {
                name: "b.sofa".to_string(),
                data: b"01234567".to_vec(),
            }
        );
    }

    /// The expiry of an older transfer leaves nothing behind that could hit
    /// a newer one: once B holds the slot, the clock and the owner that count
    /// are B's.
    #[test]
    fn the_expiry_of_an_older_transfer_does_not_reach_a_newer_one() {
        let t0 = Instant::now();
        let mut slot = open(A, 12, 1, t0);
        // A's transfer expires; B begins later.
        slot.expire(t0 + IDLE_TIMEOUT, nobody_gone).unwrap();
        let t1 = t0 + IDLE_TIMEOUT + Duration::from_secs(5);
        slot.begin(B, "b.sofa", 4, t1);
        assert_eq!(
            slot.expire(t1 + Duration::from_secs(1), |owner| *owner == A),
            None
        );
        assert_eq!(slot.chunk(&A, 1, b"AAAA", t1), Chunk::Ignored);
        assert!(slot.is_open());

        // B replaces A's stale transfer before it expired: A's age is not
        // inherited, and A's connection closing does not drop B's.
        let mut slot = open(A, 12, 1, t0);
        let t1 = t0 + IDLE_TIMEOUT - Duration::from_secs(1);
        slot.begin(B, "b.sofa", 4, t1);
        assert_eq!(slot.expire(t0 + IDLE_TIMEOUT, |owner| *owner == A), None);
        assert_eq!(slot.chunk(&B, 0, b"wxyz", t1), Chunk::Accepted);
        assert!(matches!(slot.end(&B, 1), End::Complete { .. }));
    }

    /// A clock reading older than the last activity (the listener read it
    /// before handling a chunk) never expires anything.
    #[test]
    fn an_earlier_clock_reading_expires_nothing() {
        let t0 = Instant::now();
        let mut slot = open(A, 12, 1, t0 + Duration::from_secs(60));
        assert_eq!(slot.expire(t0, nobody_gone), None);
    }
}
